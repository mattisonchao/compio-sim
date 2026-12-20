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

use std::sync::OnceLock;

/// Returns `true` when this call site should take its unusual path.
///
/// `buggify!()` fires with probability 1/4 at an enabled site;
/// `buggify!(p)` with probability `p`. Without `--cfg compio_sim`, and
/// outside a simulation, it is always `false`. See the [crate] docs.
#[cfg(compio_sim)]
#[macro_export]
macro_rules! buggify {
    () => {
        $crate::buggify!(0.25)
    };
    ($p:expr) => {{
        static SITE: $crate::hook::Site = $crate::hook::Site {
            file: ::core::file!(),
            line: ::core::line!(),
            column: ::core::column!(),
        };
        $crate::hook::buggify(&SITE, $p)
    }};
}

/// Returns `true` when this call site should take its unusual path.
///
/// `buggify!()` fires with probability 1/4 at an enabled site;
/// `buggify!(p)` with probability `p`. Without `--cfg compio_sim`, and
/// outside a simulation, it is always `false`. See the [crate] docs.
#[cfg(not(compio_sim))]
#[macro_export]
macro_rules! buggify {
    () => {
        false
    };
    ($p:expr) => {{
        // Type-checked, never evaluated.
        if false {
            let _: f64 = $p;
        }
        false
    }};
}

/// Declares statics with one value per simulated process incarnation.
///
/// ```
/// compio_sim_buggify::process_local! {
///     static NAME: String = String::from("unnamed");
///     pub(crate) static PEERS: std::sync::Mutex<Vec<u32>> = Default::default();
/// }
///
/// assert_eq!(NAME.with(|name| name.len()), 7);
/// ```
///
/// The value type must be `Send + Sync + 'static`, as for any static. See
/// the [crate] docs.
#[macro_export]
macro_rules! process_local {
    ($($(#[$attr:meta])* $vis:vis static $name:ident: $ty:ty = $init:expr;)*) => {
        $(
            $(#[$attr])*
            $vis static $name: $crate::ProcessLocal<$ty> = $crate::ProcessLocal::new(|| $init);
        )*
    };
}

/// A static with one value per simulated process incarnation, declared with
/// [`process_local!`].
pub struct ProcessLocal<T> {
    init: fn() -> T,
    // The value outside any simulation.
    global: OnceLock<T>,
}

impl<T: Send + Sync + 'static> ProcessLocal<T> {
    #[doc(hidden)]
    pub const fn new(init: fn() -> T) -> Self {
        Self {
            init,
            global: OnceLock::new(),
        }
    }

    /// Calls `f` with the value of the current process, made on first use.
    ///
    /// # Panics
    ///
    /// Panics if the simulator hands back a value of another type, which
    /// would be a bug in compio-sim.
    pub fn with<R>(&'static self, f: impl FnOnce(&T) -> R) -> R {
        #[cfg(compio_sim)]
        {
            let key = self as *const Self as usize;
            let init = self.init;
            let make = move || -> std::rc::Rc<dyn std::any::Any> { std::rc::Rc::new(init()) };
            if let Some(value) = hook::local(key, &make) {
                let value = value
                    .downcast_ref::<T>()
                    .expect("compio-sim-buggify: a process-local value changed type");
                return f(value);
            }
        }
        f(self.global.get_or_init(self.init))
    }
}

impl<T> std::fmt::Debug for ProcessLocal<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessLocal").finish_non_exhaustive()
    }
}

/// The connection to the simulator, installed by compio-sim while a
/// simulation runs on the thread. Not for use outside compio-sim.
#[cfg(compio_sim)]
#[doc(hidden)]
pub mod hook {
    use std::any::Any;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// A `buggify!` call site.
    #[derive(Debug)]
    pub struct Site {
        /// The file of the call.
        pub file: &'static str,
        /// The line of the call.
        pub line: u32,
        /// The column of the call.
        pub column: u32,
    }

    /// What a simulator provides.
    pub trait Hook {
        /// Whether `site` fires now, `fire` being its firing probability.
        fn buggify(&self, site: &'static Site, fire: f64) -> bool;

        /// The value of the process-local static `key` for the current
        /// process, made with `init` if it has none yet.
        fn local(&self, key: usize, init: &dyn Fn() -> Rc<dyn Any>) -> Rc<dyn Any>;
    }

    thread_local! {
        static HOOK: RefCell<Option<Rc<dyn Hook>>> = const { RefCell::new(None) };
    }

    /// Installs `hook` for this thread and returns the one it replaces.
    pub fn install(hook: Option<Rc<dyn Hook>>) -> Option<Rc<dyn Hook>> {
        HOOK.with(|current| current.replace(hook))
    }

    fn current() -> Option<Rc<dyn Hook>> {
        HOOK.try_with(|current| current.borrow().clone())
            .ok()
            .flatten()
    }

    #[doc(hidden)]
    pub fn buggify(site: &'static Site, fire: f64) -> bool {
        current().is_some_and(|hook| hook.buggify(site, fire))
    }

    pub(crate) fn local(key: usize, init: &dyn Fn() -> Rc<dyn Any>) -> Option<Rc<dyn Any>> {
        current().map(|hook| hook.local(key, init))
    }
}
