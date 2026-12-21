//! Fault injection points and per-process and per-core state for code
//! tested with [compio-sim].
//!
//! This crate is small and has no dependencies, so library code can depend
//! on it directly while compio-sim itself stays a dev-dependency. Without
//! `--cfg compio_sim` it compiles away: [`buggify!`] is `false`, [`value`] is
//! `None`, [`barrier`] returns at once, [`process_local!`] is a plain lazily
//! made static and [`core_local!`] is the `thread_local!` it declares.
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
//! # Named failpoints
//!
//! `buggify!(name = "wal-read")` (or `buggify!(name = "wal-read", p = 0.1)`)
//! gives the site a name. Sites that share a name are one failpoint: they are
//! enabled together, and the trace and the coverage report show the name. A
//! test can force a named failpoint on, with a probability, or off, and hand
//! it a value of any type that the site reads with [`value`]; the forcing
//! functions are in compio-sim's `buggify` module. `buggify!(name = "wal-read",
//! off)` is a site that fires only when a test forces it, and draws nothing
//! from the seed. This replaces a failpoint registry:
//!
//! ```
//! use std::io;
//!
//! use compio_sim_buggify::buggify;
//!
//! fn read_next() -> io::Result<Vec<u8>> {
//!     if buggify!(name = "wal-read-next", p = 0.01) {
//!         let kind = compio_sim_buggify::value("wal-read-next").unwrap_or(io::ErrorKind::Other);
//!         return Err(io::Error::from(kind));
//!     }
//!     Ok(Vec::new())
//! }
//! # assert!(read_next().is_ok());
//! ```
//!
//! # Barriers
//!
//! [`barrier`] marks a named point where a test can pause the code under
//! test, look at the simulation, and resume the task, fail it or let it go
//! on after a delay; the test side is compio-sim's `barrier` module. A
//! barrier that no test registered, and every barrier outside a simulation,
//! returns `Ok(())` at once.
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
//! # `core_local!`
//!
//! Every core of every simulated process runs on the same OS thread, so a
//! `thread_local!` is shared by all of them, while on a real machine each
//! core's thread has its own. A per-thread registry (a connection pool, a
//! cache, the receivers of a thread-per-core server) declared with
//! `core_local!` instead gets one value per core of each process
//! incarnation, made on first use and dropped when the process is killed.
//! Code outside any process gets one value per simulation, and code outside
//! any simulation the plain `thread_local!`. The syntax is that of
//! `thread_local!`, and the value need not be `Send` or `Sync`.
//!
//! ```
//! use std::cell::RefCell;
//! use std::collections::BTreeMap;
//!
//! compio_sim_buggify::core_local! {
//!     /// This core's open connections, by peer.
//!     static CONNECTIONS: RefCell<BTreeMap<String, u32>> = RefCell::new(BTreeMap::new());
//! }
//!
//! CONNECTIONS.with(|c| c.borrow_mut().insert("db-1".to_owned(), 7));
//! ```
//!
//! [compio-sim]: https://github.com/mattisonchao/compio-sim

mod barrier;
mod core_local;
mod macros;
mod process_local;
mod value;

#[cfg(compio_sim)]
#[doc(hidden)]
pub mod hook;

pub use self::barrier::barrier;
pub use self::core_local::CoreLocal;
pub use self::process_local::ProcessLocal;
pub use self::value::value;
