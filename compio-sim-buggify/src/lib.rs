//! Fault injection points and per-process state for code tested with
//! [compio-sim].
//!
//! This crate is small and has no dependencies, so library code can depend
//! on it directly while compio-sim itself stays a dev-dependency. Without
//! `--cfg compio_sim` it compiles away: [`buggify!`] is `false` and
//! [`process_local!`] is a plain lazily made static.
//!
//! # `buggify!`
//!
//! Marks a place where the code may take an unusual but legal path: a
//! shorter timeout, an early flush, a spurious retry. In a simulation each
//! call site is enabled or not per seed (with probability 1/4, the first time
//! it is reached), and an enabled site then fires with probability 1/4 each
//! time, or with the probability given. Both choices come from the seed and
//! are recorded in the trace, so a run that hits a bug replays.
//!
//! ```
//! # use std::time::Duration;
//! use compio_sim_buggify::buggify;
//!
//! fn flush_interval() -> Duration {
//!     if buggify!() {
//!         return Duration::from_millis(1);
//!     }
//!     Duration::from_secs(1)
//! }
//! # assert_eq!(flush_interval(), Duration::from_secs(1));
//! ```
//!
//! # `process_local!`
//!
//! All simulated processes share one OS thread and one address space, so a
//! plain `static` is shared by every process and survives a crash. State
//! that a real process would lose when it dies — registries, caches,
//! counters — belongs in a `process_local!`: inside a simulation there is one
//! value per process incarnation, made on first use and dropped when the
//! process is killed. Code outside any process gets one value per
//! simulation, and code outside any simulation the plain static.
//!
//! ```
//! use std::sync::atomic::{AtomicU64, Ordering};
//!
//! compio_sim_buggify::process_local! {
//!     /// Requests served by this process.
//!     static SERVED: AtomicU64 = AtomicU64::new(0);
//! }
//!
//! SERVED.with(|served| served.fetch_add(1, Ordering::Relaxed));
//! ```
//!
//! [compio-sim]: https://github.com/mattisonchao/compio-sim

mod macros;
mod process_local;

#[cfg(compio_sim)]
#[doc(hidden)]
pub mod hook;

pub use self::process_local::ProcessLocal;
