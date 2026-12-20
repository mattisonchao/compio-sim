//! [`ProcessLocal`], the static behind [`process_local!`](crate::process_local).

use std::sync::OnceLock;

/// A static with one value per simulated process incarnation, declared with
/// [`process_local!`](crate::process_local!).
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
            if let Some(value) = crate::hook::local(key, &make) {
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
