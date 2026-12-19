//! Virtual time.
//!
//! Inside a simulation, compio's own time API — [`compio::time::sleep`],
//! [`compio::time::timeout`], [`compio::time::Instant::now`] and the rest —
//! already follows the virtual clock. This module adds what compio has no
//! name for.

use std::time::Duration;

use crate::context;

/// Virtual time elapsed since the running simulation started.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn elapsed() -> Duration {
    context::with(|shared| shared.clock.elapsed())
}
