//! The run loop's pass that polls the runtimes with something to pick up.

use std::time::Duration;

use compio::runtime::Runtime;

use super::Sim;
use crate::context::Active;

impl Sim {
    /// Polls each of `runtimes` that has finished I/O, expired timers,
    /// deferred work or cross-thread wakes to pick up, in order. A runtime
    /// with none would do nothing: skipping it changes nothing, in order or
    /// otherwise. A single runtime is always polled.
    ///
    /// Whether a world event is due, which any driver's poll runs, is the
    /// same for every runtime until one is polled: it is asked only for a
    /// runtime with no work of its own, and the answer is kept until the
    /// next poll, rather than asked again for each such runtime.
    pub(super) fn poll_runtimes(&self, runtimes: &[(Active, Runtime)]) {
        let poll = |(process, rt): &(Active, Runtime)| {
            self.shared
                .as_active(*process, || rt.poll_with(Some(Duration::ZERO)));
        };
        #[cfg(compio_sim)]
        if self.ready_on.get() {
            self.poll_listed(runtimes, poll);
            return;
        }
        #[cfg(compio_sim)]
        if runtimes.len() > 1 {
            // Every runtime reads this clock, so one reading serves the
            // runtimes asked until the next poll. A poll can move it: a
            // blocking closure it runs may spin on the clock. So the clock
            // is read again after each poll, as whether an event is due is
            // asked again.
            let read = || compio::runtime::time::Clock::now(&*self.shared.clock);
            let mut now = read();
            let mut due = None;
            for runtime in runtimes {
                if runtime.1.needs_poll_at(now)
                    || *due.get_or_insert_with(|| self.world.event_due())
                {
                    poll(runtime);
                    now = read();
                    due = None;
                }
            }
            return;
        }
        for runtime in runtimes {
            poll(runtime);
        }
    }

    /// The same pass, from the sets of runtimes that may have work: it polls
    /// the same runtimes in the same order.
    ///
    /// At each place in the list, the runtime there is polled if it needs a
    /// poll, or if a world event is due, as when every runtime is asked.
    /// Whether the context's drivers must reap is shared by every runtime,
    /// so it is asked of the context, not of each. Otherwise the pass goes
    /// on to the next runtime that needs a poll: those between need none.
    /// The clock is read again after each poll, which may move it, and each
    /// runtime polled is looked at again afterwards, whatever it was polled
    /// for.
    #[cfg(compio_sim)]
    #[inline(never)]
    fn poll_listed(&self, runtimes: &[(Active, Runtime)], poll: impl Fn(&(Active, Runtime))) {
        let read = || compio::runtime::time::Clock::now(&*self.shared.clock);
        let mut now = read();
        let mut due = None;
        let mut at = 0;
        while at < runtimes.len() {
            let next = self.sets().next_needing_poll(runtimes, at, now);
            let index = if next == Some(at)
                || compio::driver::sim::reap_due()
                || *due.get_or_insert_with(|| self.world.event_due())
            {
                at
            } else {
                match next {
                    Some(index) => index,
                    None => break,
                }
            };
            poll(&runtimes[index]);
            now = read();
            due = None;
            at = index + 1;
        }
    }
}
