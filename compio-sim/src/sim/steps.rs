//! The run loop's passes over its runtimes: tick one with tasks queued, tick
//! each in turn, and find the next timeout. With many runtimes they walk the
//! sets of those that may have work (see `ready.rs`) instead of every one;
//! those walks are kept out of line, so that a simulation with few runtimes
//! runs the loop it ran before.

#[cfg(compio_sim)]
use std::cell::RefMut;
use std::time::Duration;

use compio::runtime::Runtime;

use super::Sim;
#[cfg(compio_sim)]
use super::ready::{READY_FROM, Ready};
use crate::context::Active;

impl Sim {
    /// The sets, which the run loop keeps when `ready_on`.
    #[cfg(compio_sim)]
    pub(super) fn sets(&self) -> RefMut<'_, Ready> {
        RefMut::map(self.ready.borrow_mut(), |ready| {
            ready.as_mut().expect("kept from the switch on")
        })
    }

    /// The run loop's list of runtimes is now `runtimes`, of `version`: the
    /// sets follow it, from the first list of [`READY_FROM`] runtimes on.
    #[cfg(compio_sim)]
    pub(super) fn follow_ready(&self, version: u64, runtimes: &[(Active, Runtime)]) {
        if !self.ready_on.get() {
            if runtimes.len() < READY_FROM {
                return;
            }
            *self.ready.borrow_mut() = Some(Ready::new());
            self.ready_on.set(true);
        }
        self.sets().follow(version, runtimes);
    }

    /// Futures of runtime `index` of the list were polled: in its tick, or
    /// the future given to `block_on` on the root runtime.
    #[inline(always)]
    pub(super) fn ran(&self, index: usize, runtime: &Runtime) {
        #[cfg(compio_sim)]
        if self.ready_on.get() {
            self.ran_listed(index, runtime);
        }
        #[cfg(not(compio_sim))]
        let _ = (index, runtime);
    }

    #[cfg(compio_sim)]
    #[inline(never)]
    fn ran_listed(&self, index: usize, runtime: &Runtime) {
        self.sets().ran(index, runtime);
    }

    /// Runs one tick of a runtime that has tasks queued, and returns whether
    /// there was one. With several, the choice follows the scheduling: drawn
    /// from the seed, or in turn.
    #[inline(always)]
    pub(super) fn tick_ready(&self, runtimes: &[(Active, Runtime)]) -> bool {
        #[cfg(compio_sim)]
        if self.ready_on.get() {
            return self.tick_ready_listed(runtimes);
        }
        let Some(index) = self.picker.borrow_mut().pick_ready(runtimes) else {
            return false;
        };
        let (process, rt) = &runtimes[index];
        self.tick(*process, rt);
        true
    }

    #[cfg(compio_sim)]
    #[inline(never)]
    fn tick_ready_listed(&self, runtimes: &[(Active, Runtime)]) -> bool {
        let index = {
            let mut ready = self.sets();
            let n = ready.with_tasks(runtimes);
            let ready = &*ready;
            self.picker.borrow_mut().pick_among(
                n,
                |i| ready.nth_with_task(i),
                |last| ready.with_task_after(last),
                runtimes,
            )
        };
        let Some(index) = index else {
            return false;
        };
        let (process, rt) = &runtimes[index];
        self.tick(*process, rt);
        self.ran_listed(index, rt);
        true
    }

    /// Whether a runtime has tasks queued.
    #[inline(always)]
    pub(super) fn any_scheduled(&self, runtimes: &[(Active, Runtime)]) -> bool {
        #[cfg(compio_sim)]
        if self.ready_on.get() {
            return self.any_scheduled_listed(runtimes);
        }
        runtimes.iter().any(|(_, rt)| rt.has_scheduled_tasks())
    }

    #[cfg(compio_sim)]
    #[inline(never)]
    fn any_scheduled_listed(&self, runtimes: &[(Active, Runtime)]) -> bool {
        self.sets().next_with_task(runtimes, 0).is_some()
    }

    /// Ticks every runtime, in order.
    #[inline(always)]
    pub(super) fn tick_all(&self, runtimes: &[(Active, Runtime)]) {
        #[cfg(compio_sim)]
        if self.ready_on.get() {
            self.tick_all_listed(runtimes);
            return;
        }
        for (process, rt) in runtimes.iter() {
            self.tick(*process, rt);
        }
    }

    /// The same pass, with the sets kept. A tick of a runtime with no task
    /// queued does something only to take a panic that waits to fail the
    /// run, or to poll for an op cancelled since a tick last looked: the pass
    /// ticks only those it would do something for. It walks the set as it is
    /// while it goes, so that a task one tick wakes on a runtime further on
    /// runs in this pass, and one woken on a runtime before it in the next,
    /// as when every runtime is ticked.
    #[cfg(compio_sim)]
    #[inline(never)]
    fn tick_all_listed(&self, runtimes: &[(Active, Runtime)]) {
        let mut at = 0;
        while at < runtimes.len() {
            let idle_acts = self.shared.panic_pending() || self.world.cancelled_pending();
            let next = if idle_acts {
                Some(at)
            } else {
                self.sets().next_with_task(runtimes, at)
            };
            let Some(index) = next else {
                break;
            };
            let (process, rt) = &runtimes[index];
            self.tick(*process, rt);
            self.ran_listed(index, rt);
            at = index + 1;
        }
    }

    /// The least of the runtimes' timeouts: when the first timer is due.
    #[inline(always)]
    pub(super) fn timeout(&self, runtimes: &[(Active, Runtime)]) -> Option<Duration> {
        #[cfg(compio_sim)]
        if self.ready_on.get() {
            return self.timeout_listed(runtimes);
        }
        runtimes
            .iter()
            .filter_map(|(_, rt)| rt.current_timeout())
            .min()
    }

    #[cfg(compio_sim)]
    #[inline(never)]
    fn timeout_listed(&self, runtimes: &[(Active, Runtime)]) -> Option<Duration> {
        self.sets().timeout(runtimes)
    }
}
