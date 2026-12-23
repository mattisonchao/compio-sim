//! Which runtimes may have tasks queued, kept from the flag each executor
//! sets when one may have, so that the run loop asks only those.

use compio::runtime::Runtime;

use crate::context::Active;

/// The runtimes of the run loop's list, in its order, and whether each may
/// have tasks queued.
///
/// The run loop asks at every step which runtimes have tasks queued. Under
/// `--cfg compio_sim` each executor sets a flag whenever a task becomes
/// runnable, a wake from another thread is pushed, or tasks are doomed (see
/// `Runtime::became_ready`). A runtime whose last answer was "none" is
/// asked again only once its flag is set: the flag is cleared before each
/// question, so a change after the question sets it again. The answers are
/// those every runtime would give.
#[derive(Debug, Default)]
pub(crate) struct Readiness {
    #[cfg(all(compio_sim, target_os = "linux"))]
    runtimes: Vec<Entry>,
}

#[cfg(all(compio_sim, target_os = "linux"))]
#[derive(Debug)]
struct Entry {
    became_ready: std::sync::Arc<std::sync::atomic::AtomicBool>,
    // Whether it had tasks queued when last asked.
    had_tasks: bool,
}

impl Readiness {
    /// The run loop's list is now `runtimes`: each may have tasks queued.
    pub(crate) fn reset(&mut self, runtimes: &[(Active, Runtime)]) {
        #[cfg(all(compio_sim, target_os = "linux"))]
        {
            self.runtimes = runtimes
                .iter()
                .map(|(_, rt)| Entry {
                    became_ready: rt.became_ready(),
                    had_tasks: true,
                })
                .collect();
        }
        #[cfg(not(all(compio_sim, target_os = "linux")))]
        let _ = runtimes;
    }

    /// Whether `rt`, at `index` in the list, has tasks queued, as
    /// `rt.has_scheduled_tasks()` says.
    pub(crate) fn has_tasks(&mut self, index: usize, rt: &Runtime) -> bool {
        #[cfg(all(compio_sim, target_os = "linux"))]
        if let Some(entry) = self.runtimes.get_mut(index) {
            use std::sync::atomic::Ordering;
            // Cleared before the question, so that a task made runnable after
            // it sets the flag again. The swap reads the last value set, so a
            // wake another thread pushed before setting it is seen.
            if entry.became_ready.load(Ordering::Relaxed) {
                entry.became_ready.swap(false, Ordering::AcqRel);
            } else if !entry.had_tasks {
                return false;
            }
            entry.had_tasks = rt.has_scheduled_tasks();
            return entry.had_tasks;
        }
        let _ = index;
        rt.has_scheduled_tasks()
    }
}
