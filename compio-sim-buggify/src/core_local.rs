//! [`CoreLocal`], the static behind [`core_local!`](crate::core_local).

use std::thread::LocalKey;

/// A thread-local with one value per simulated core, declared with
/// [`core_local!`](crate::core_local!).
///
/// Outside a simulation, and without `--cfg compio_sim`, it is the
/// `thread_local!` it wraps.
pub struct CoreLocal<T: 'static> {
    // The plain thread-local, used outside any simulation.
    fallback: LocalKey<T>,
    // Makes the value of a simulated core.
    #[cfg_attr(not(compio_sim), allow(dead_code))]
    init: fn() -> T,
}

impl<T: 'static> CoreLocal<T> {
    #[doc(hidden)]
    pub const fn new(fallback: LocalKey<T>, init: fn() -> T) -> Self {
        Self { fallback, init }
    }

    /// Calls `f` with the value of the current core, made on first use.
    ///
    /// # Panics
    ///
    /// Panics where [`LocalKey::with`] panics: outside a simulation, when
    /// called while the thread's thread-locals are being destroyed. Also
    /// panics if the simulator hands back a value of another type, which
    /// would be a bug in compio-sim.
    pub fn with<R>(&'static self, f: impl FnOnce(&T) -> R) -> R {
        #[cfg(compio_sim)]
        {
            let key = self as *const Self as usize;
            let init = self.init;
            let make = move || -> std::rc::Rc<dyn std::any::Any> { std::rc::Rc::new(init()) };
            if let Some(value) = crate::hook::core_local(key, &make) {
                let value = value
                    .downcast_ref::<T>()
                    .expect("compio-sim-buggify: a core-local value changed type");
                return f(value);
            }
        }
        self.fallback.with(f)
    }
}

impl<T: 'static> std::fmt::Debug for CoreLocal<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreLocal").finish_non_exhaustive()
    }
}
