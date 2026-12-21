//! The simulation running on this thread, for the free functions.

use std::cell::RefCell;
use std::rc::Rc;

use crate::process::Process;

mod shared;

#[cfg(all(compio_sim, target_os = "linux"))]
pub(crate) use self::shared::setup_entropy;
pub(crate) use self::shared::{DEFAULT_WALL_EPOCH, Shared};

/// Who the run loop is driving: a process and one of its cores, or `None` for
/// the code outside any process.
pub(crate) type Active = Option<(Process, usize)>;

thread_local! {
    static CURRENT: RefCell<Option<Rc<Shared>>> = const { RefCell::new(None) };
}

/// Makes `shared` the current simulation until the guard is dropped, then
/// restores the previous one (simulations may nest).
pub(crate) fn enter(shared: Rc<Shared>) -> EnterGuard {
    #[cfg(compio_sim)]
    let previous_hook = compio_sim_buggify::hook::install(Some(shared.clone()));
    let previous = CURRENT.with(|current| current.borrow_mut().replace(shared));
    EnterGuard {
        previous,
        #[cfg(compio_sim)]
        previous_hook,
    }
}

/// Leaves the current simulation, if any, until the guard is dropped.
pub(crate) fn leave() -> EnterGuard {
    #[cfg(compio_sim)]
    let previous_hook = compio_sim_buggify::hook::install(None);
    let previous = CURRENT.with(|current| current.borrow_mut().take());
    EnterGuard {
        previous,
        #[cfg(compio_sim)]
        previous_hook,
    }
}

pub(crate) struct EnterGuard {
    previous: Option<Rc<Shared>>,
    // The `buggify!` and `process_local!` hook to restore.
    #[cfg(compio_sim)]
    previous_hook: Option<Rc<dyn compio_sim_buggify::hook::Hook>>,
}

impl Drop for EnterGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        CURRENT.with(|current| *current.borrow_mut() = previous);
        #[cfg(compio_sim)]
        compio_sim_buggify::hook::install(self.previous_hook.take());
    }
}

pub(crate) fn try_with<T>(f: impl FnOnce(&Shared) -> T) -> Option<T> {
    let shared = CURRENT.with(|current| current.borrow().clone())?;
    Some(f(&shared))
}

/// The current simulation, if any, without ever panicking: libc calls made
/// while the thread is torn down land here too, and so do the reports of
/// panics nobody reads.
pub(crate) fn current() -> Option<Rc<Shared>> {
    CURRENT
        .try_with(|current| current.try_borrow().ok().and_then(|c| c.clone()))
        .ok()
        .flatten()
}

#[track_caller]
pub(crate) fn with<T>(f: impl FnOnce(&Shared) -> T) -> T {
    match try_with(f) {
        Some(value) => value,
        None => panic!("compio-sim: this function must be called inside a simulation"),
    }
}

/// Whether this thread is running inside a simulation.
#[must_use]
pub fn is_simulation() -> bool {
    try_with(|_| ()).is_some()
}

/// The seed of the simulation running on this thread, if any.
#[must_use]
pub fn seed() -> Option<u64> {
    try_with(|shared| shared.seed)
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
    let _left = leave();
    f()
}
