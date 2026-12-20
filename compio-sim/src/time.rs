//! Virtual time.
//!
//! Inside a simulation, compio's own time API — [`compio::time::sleep`],
//! [`compio::time::timeout`], [`compio::time::Instant::now`] and the rest —
//! already follows the virtual clock. This module adds what compio has no
//! name for.

use std::time::Duration;

use crate::context;
use crate::machine::Machine;

/// Virtual time elapsed since the running simulation started.
///
/// # Panics
///
/// Panics when called outside a simulation.
#[must_use]
pub fn elapsed() -> Duration {
    context::with(|shared| shared.clock.elapsed())
}

/// Sets how far the wall clock of `machine` is off, in nanoseconds: ahead
/// when positive, behind when negative. Clocks start without skew.
///
/// Only wall-clock time skews; the monotonic clock and timers run at the
/// same pace on every machine. With `--cfg compio_sim` on Linux, wall-clock
/// reads inside a process of the machine (`SystemTime::now`,
/// `clock_gettime(CLOCK_REALTIME)`) include the skew; see also
/// [`current_clock_skew`].
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn set_clock_skew(machine: Machine, nanos: i64) {
    context::with(|shared| {
        let mut skews = shared.clock_skews.borrow_mut();
        if nanos == 0 {
            skews.remove(&machine);
        } else {
            skews.insert(machine, nanos);
        }
    });
}

/// How far the wall clock of `machine` is off, in nanoseconds.
///
/// # Panics
///
/// Panics when called outside a simulation.
#[must_use]
pub fn clock_skew(machine: Machine) -> i64 {
    context::with(|shared| {
        shared
            .clock_skews
            .borrow()
            .get(&machine)
            .copied()
            .unwrap_or(0)
    })
}

/// How far the wall clock of the calling code is off, in nanoseconds: the
/// skew of its process's machine, or zero outside any process or outside a
/// simulation.
pub fn current_clock_skew() -> i64 {
    context::try_with(|_| ())
        .and_then(|()| crate::machine::current())
        .map_or(0, clock_skew)
}

/// The wall-clock skew of the machine whose process `shared` is driving, for
/// the clock interposer. It must not panic: any code may read the clock.
#[cfg(all(compio_sim, target_os = "linux"))]
pub(crate) fn active_skew(shared: &context::Shared) -> i64 {
    let Some(process) = shared.active() else {
        return 0;
    };
    let Ok(cluster) = shared.cluster.try_borrow() else {
        return 0;
    };
    let machine = cluster.process(process).machine;
    shared
        .clock_skews
        .try_borrow()
        .ok()
        .and_then(|skews| skews.get(&machine).copied())
        .unwrap_or(0)
}

/// How a simulation treats code that busy-waits on the clock: a loop that
/// reads `Instant::now()` or `clock_gettime` until it passes a target,
/// without ever yielding. Set it with
/// [`Builder::clock_spin`](crate::Builder::clock_spin).
///
/// With `--cfg compio_sim` on Linux, virtual time only moves between
/// scheduler steps, so such a loop would never end. Instead, once one step
/// has read the clock `threshold` times, each further
/// read moves virtual time forward by `step`, about what a
/// read takes on a real machine, and the loop finishes after a bounded
/// number of reads. Code that reads the clock less often never sees a
/// difference. After `limit` reads in one step, the clock
/// read fails, which makes `Instant::now()` panic out of the loop, and the
/// run fails with [`Error::Livelock`](crate::Error::Livelock).
///
/// ```
/// use std::time::Duration;
///
/// use compio_sim::time::ClockSpin;
///
/// let spin = ClockSpin::default()
///     .threshold(10_000)
///     .step(Duration::from_nanos(50))
///     .limit(1_000_000);
/// compio_sim::Builder::new().clock_spin(spin);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClockSpin {
    /// Clock reads in one scheduler step before each read moves time.
    pub threshold: u64,
    /// How far virtual time moves on each read past the threshold.
    pub step: Duration,
    /// Clock reads in one scheduler step after which the run fails; `None`
    /// never fails.
    pub limit: Option<u64>,
}

impl Default for ClockSpin {
    /// 100,000 reads, then 100 ns per read, failing at 10,000,000 reads
    /// (about a second of virtual time spent spinning).
    fn default() -> Self {
        Self {
            threshold: 100_000,
            step: Duration::from_nanos(100),
            limit: Some(10_000_000),
        }
    }
}

impl ClockSpin {
    /// Sets how many clock reads one scheduler step makes before each
    /// further read moves time.
    #[must_use]
    pub fn threshold(mut self, reads: u64) -> Self {
        self.threshold = reads;
        self
    }

    /// Sets how far virtual time moves on each read past the threshold.
    #[must_use]
    pub fn step(mut self, step: Duration) -> Self {
        self.step = step;
        self
    }

    /// Sets after how many clock reads in one scheduler step the run fails
    /// with [`Error::Livelock`](crate::Error::Livelock); `None` never fails.
    #[must_use]
    pub fn limit(mut self, reads: impl Into<Option<u64>>) -> Self {
        self.limit = reads.into();
        self
    }
}
