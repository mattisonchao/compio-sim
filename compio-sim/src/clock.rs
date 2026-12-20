use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use compio::runtime::time::Clock;

/// A clock that only moves when the simulation moves it.
///
/// It reads as a fixed origin plus the virtual time elapsed so far. The origin
/// is a real [`Instant`] taken when the clock is made, because compio's
/// [`Clock`] returns `std` instants; only differences between readings are
/// meaningful, and those depend on the seed alone.
#[derive(Debug)]
pub(crate) struct VirtualClock {
    origin: Instant,
    elapsed_nanos: AtomicU64,
}

impl VirtualClock {
    #[allow(
        clippy::disallowed_methods,
        reason = "without interposition the origin is the real instant the simulation starts"
    )]
    pub(crate) fn new() -> Self {
        Self {
            // With libc interposed, the origin is a fixed instant, the one the
            // monotonic clocks read inside a simulation at virtual time zero.
            #[cfg(all(compio_sim, target_os = "linux"))]
            origin: crate::interpose::clock::origin(),
            #[cfg(not(all(compio_sim, target_os = "linux")))]
            origin: Instant::now(),
            elapsed_nanos: AtomicU64::new(0),
        }
    }

    /// Virtual time since the clock was made.
    pub(crate) fn elapsed(&self) -> Duration {
        Duration::from_nanos(self.elapsed_nanos.load(Ordering::Acquire))
    }

    /// Moves the clock forward by `by` and returns the new elapsed time.
    pub(crate) fn advance(&self, by: Duration) -> Duration {
        let by = u64::try_from(by.as_nanos()).expect("virtual time step overflows u64 nanoseconds");
        let before = self.elapsed_nanos.fetch_add(by, Ordering::AcqRel);
        let after = before
            .checked_add(by)
            .expect("virtual time overflows u64 nanoseconds");
        Duration::from_nanos(after)
    }
}

impl Clock for VirtualClock {
    fn now(&self) -> Instant {
        self.origin + self.elapsed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advances_only_when_told() {
        let clock = VirtualClock::new();
        let start = clock.now();
        assert_eq!(clock.now(), start);
        assert_eq!(
            clock.advance(Duration::from_secs(3)),
            Duration::from_secs(3)
        );
        assert_eq!(clock.now() - start, Duration::from_secs(3));
        assert_eq!(clock.elapsed(), Duration::from_secs(3));
    }
}
