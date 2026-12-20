//! Deterministic simulation testing for [compio].
//!
//! A [`Sim`] runs async code on a compio runtime whose clock is virtual:
//! when no task can run, time jumps to the next timer instead of sleeping, so
//! a test full of long timeouts finishes at once. Random choices come from
//! [`rand`], seeded per run, and every time jump and draw is recorded in a
//! [`Trace`], so a failing seed can be replayed and a lost replay pinpointed.
//!
//! Most tests use the `#[compio_sim::test]` attribute (feature `macros`, on
//! by default), which runs an `async fn` once per seed through
//! [`runner::run`]. Without the attribute it looks like this:
//!
//! ```
//! use std::time::Duration;
//!
//! compio_sim::runner::run("retries_back_off", || async {
//!     let jitter = Duration::from_millis(compio_sim::rand::below(100));
//!     compio::time::sleep(Duration::from_secs(60) + jitter).await;
//!     assert!(compio_sim::time::elapsed() >= Duration::from_secs(60));
//! });
//! ```
//!
//! # Limitations
//!
//! Without `--cfg compio_sim`, only compio's time and [`rand`] are
//! simulated. Sockets, files, blocking tasks and other threads use the kernel
//! and real time, and [`std::time::Instant`], [`std::time::SystemTime`] and
//! the OS random source are real. Code that uses them still runs, but is not
//! guaranteed to replay from its seed. See [`Builder::io_grace`].
//!
//! With `--cfg compio_sim` on Linux, sockets and files run on an in-memory
//! world, and compio-sim replaces libc's clock and random functions: `std`
//! clocks read virtual time, and the OS random source (behind hash map keys,
//! `rand`, `getrandom`, TLS libraries) is seeded from the simulation. Calls
//! that go around compio to the real machine are reported; see [`escape`].
//!
//! [compio]: https://docs.rs/compio

#[cfg(compio_sim)]
mod buggify;
mod clock;
mod cluster;
mod context;
pub mod coverage;
pub mod escape;
#[cfg(compio_sim)]
pub mod fs;
mod host;
#[cfg(all(compio_sim, target_os = "linux"))]
mod interpose;
pub mod lifecycle;
pub mod linearizability;
pub mod machine;
#[cfg(compio_sim)]
pub mod net;
pub mod process;
pub mod rand;
pub mod runner;
mod sched;
mod sim;
pub mod time;
mod trace;
pub mod workload;
#[cfg(compio_sim)]
mod world;

pub use compio_sim_buggify::{ProcessLocal, buggify, process_local};
#[cfg(feature = "macros")]
pub use compio_sim_macros::test;

pub use crate::escape::Escapes;
pub use crate::sched::Scheduling;
pub use crate::sim::{Builder, Error, Sim};
pub use crate::trace::{Divergence, Event, Stream, Trace};

pub use crate::process::core_index;

/// Whether this thread is running inside a simulation.
#[must_use]
pub fn is_simulation() -> bool {
    context::try_with(|_| ()).is_some()
}

/// The seed of the simulation running on this thread, if any.
#[must_use]
pub fn seed() -> Option<u64> {
    context::try_with(|shared| shared.seed)
}

/// Runs `f` as if no simulation ran on this thread.
///
/// With `--cfg compio_sim` on Linux, clocks and the OS random source are then
/// real again and calls that reach the real machine are not escapes. Use it
/// for one-time, process-wide setup that would otherwise happen inside
/// whichever simulation comes first and make it differ from its replay: for
/// example the first use of a TLS library, which probes the OS random
/// source once per process.
///
/// ```
/// use std::sync::Once;
///
/// static WARM_UP: Once = Once::new();
///
/// let mut sim = compio_sim::Builder::new().build().unwrap();
/// sim.block_on(async {
///     WARM_UP.call_once(|| compio_sim::outside_simulation(|| { /* init a library */ }));
///     assert!(compio_sim::is_simulation());
/// })
/// .unwrap();
/// ```
pub fn outside_simulation<T>(f: impl FnOnce() -> T) -> T {
    let _left = context::leave();
    f()
}
