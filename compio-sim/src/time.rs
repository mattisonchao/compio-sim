//! Virtual time.
//!
//! Inside a simulation, compio's own time API — [`compio::time::sleep`],
//! [`compio::time::timeout`], [`compio::time::Instant::now`] and the rest —
//! already follows the virtual clock. This module adds what compio has no
//! name for.

use std::time::Duration;

use crate::{context, machine::Machine};

/// Virtual time elapsed since the running simulation started.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn elapsed() -> Duration {
    context::with(|shared| shared.clock.elapsed())
}

/// Sets how far the wall clock of `machine` is off, in nanoseconds: ahead
/// when positive, behind when negative. Clocks start without skew.
///
/// Only wall-clock time skews; the monotonic clock and timers run at the
/// same pace on every machine. Wall-clock reads inside a process add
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
