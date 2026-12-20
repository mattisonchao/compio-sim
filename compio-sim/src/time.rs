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
