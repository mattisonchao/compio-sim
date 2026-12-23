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
//! A simulated socket closes when libc closes its last fd: `close`, `dup2`,
//! `dup3`, `fclose`, `freopen`, `close_range`, `closefrom`, or `syscall`
//! with `SYS_close` or `SYS_close_range`. A close made by a raw system call
//! without libc (rustix's `linux_raw` backend, its default on Linux, or
//! inline assembly) is not seen when it happens: the socket stays open,
//! holding its address, until the driver next looks at every placeholder:
//! within 64 closes the simulation sees, or before a run would report a
//! deadlock.
//!
//! With `--cfg compio_sim`, a closure given to
//! `compio::runtime::spawn_blocking` runs on the simulation thread, not on a
//! pool of threads: the runtime queues it and runs it after its next driver
//! poll, outside of the driver, in the order the closures were reached. It
//! may use the runtime: submit operations, such as another `spawn_blocking`,
//! and spawn tasks, which run once it returns. No other task runs and
//! virtual time does not move until it returns, so it must not wait on
//! anything the simulation produces: a channel another task sends on, a
//! socket's peer or a timer. Such a wait hangs the run, and the deadlock
//! check does not see it. Nor may it cancel its own `spawn_blocking` task.
//! As on the thread pool, a closure runs once submitted, although its task
//! is dropped before it completes; one whose process is killed first does
//! not run.
//! Keep work that needs other tasks in async code.
//!
//! # Hash maps and determinism
//!
//! `std`'s `HashMap` and `HashSet` hash with `RandomState`, whose keys come
//! from the OS random source once per thread; each new map then takes the
//! next keys from a counter the thread keeps. With `--cfg compio_sim` on
//! Linux, a thread that makes its first map inside a simulation gets its
//! keys from the seed, so its maps iterate in the same order on every run.
//! A thread that made a map before the simulation was built, or ran another
//! simulation already, keeps keys and a counter this seed did not decide: two
//! runs of the seed alone then iterate their maps differently, and if code
//! iterates a map on a wake path, tasks wake in a different order and the
//! runs split. There are two cases:
//!
//! - **Keys from the OS**, made outside any simulation: nothing replays
//!   them.
//! - **Keys from an earlier simulation** on the thread, made from its seed:
//!   the simulations on the thread replay together, in the same order on a
//!   fresh thread, but a later one does not replay alone from its seed.
//!
//! What compio-sim does about them, and what you can do:
//!
//! - The [runner] runs every seed on a fresh thread, so tests that use it
//!   need nothing more.
//! - A harness that builds simulations itself with [`Builder`] should build
//!   each on a fresh thread with [`on_fresh_thread`].
//! - [`Builder::build`] warns once per thread when it finds keys from the
//!   OS. Under [`Builder::check_determinism`], which the runner turns on
//!   when it checks determinism, the run fails instead with
//!   [`Error::StaleHashKeys`].
//! - Keys from an earlier simulation only warn, once per thread, with or
//!   without the check, so a harness can run several simulations on one
//!   thread and check each.
//! - A map that must iterate in the same order whatever thread it is made
//!   on can use a fixed hasher, such as
//!   [`BuildHasherDefault`](std::hash::BuildHasherDefault), or a `BTreeMap`.
//!
//! # `select!` and determinism
//!
//! The `select!` macros of futures and tokio poll their branches in a random
//! order, and both draw it from a generator each thread seeds from a counter
//! the whole process shares, not from the simulation's seed. When two
//! branches are ready in the same poll, which one wins then depends on how
//! many threads used `select!` before, so a seed can run differently in a
//! sweep than when it is replayed alone. Code under simulation should use
//! `select_biased!`, or `futures::future::select`, which poll in a fixed
//! order. `compio::time::timeout` polls its future before its deadline
//! (compio-dst 0.19.2-dst.7; dst.5.1 on the 0.4 line): when both are ready
//! together it returns the result, every time. A run then never takes the
//! `Elapsed` path in that case; only a deadline that passes first gives
//! `Elapsed`.
//!
//! [compio]: https://docs.rs/compio

#[cfg(compio_sim)]
pub mod barrier;
pub mod buggify;
mod clock;
mod cluster;
mod context;
pub mod coverage;
mod divergence;
pub mod escape;
mod fresh_thread;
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

pub use compio_sim_buggify::{CoreLocal, ProcessLocal, buggify, core_local, process_local};
#[cfg(feature = "macros")]
pub use compio_sim_macros::test;

pub use crate::context::{is_simulation, outside_simulation, seed};
pub use crate::divergence::DivergenceReport;
pub use crate::escape::Escapes;
pub use crate::fresh_thread::on_fresh_thread;
pub use crate::process::core_index;
pub use crate::sched::Scheduling;
pub use crate::sim::{Builder, Error, LivelockCause, Sim};
pub use crate::trace::{Divergence, Event, Stream, Trace};
