//! The runtimes that may have work, kept from their own reports once a
//! simulation has many: a step of the run loop then looks only at those,
//! not at every runtime.
//!
//! Each decision comes to the answer the loop came to by asking every
//! runtime, in the same order:
//! - the runtimes with tasks queued are kept exactly. A runtime gets a task
//!   only by a spawn on it or a wake of one of its tasks (from any thread,
//!   or a cancel of its tasks), each of which reaches its wake hook after
//!   the task is queued; whether it has one is read then, and after each of
//!   its ticks, the only place its tasks are taken;
//! - the runtimes whose driver may need a poll are a superset: a wake of one
//!   of its ops or a cancel of one reaches the wake hook too, and a look that
//!   finds no need takes a runtime out. A task that runs was woken or
//!   spawned, which put its runtime in the set, so the ops it pushes and the
//!   work they defer find it there;
//! - a timer is due once the clock reaches the deadline it was set with.
//!   Timers are set by polling futures, so in a tick of their runtime, or by
//!   the future given to `block_on` on the root runtime: the deadline is read
//!   after each. A poll fires timers, and a timer can be cancelled from
//!   anywhere: both leave a deadline that is too early, checked against the
//!   runtime when it comes first;
//! - a reap of closed placeholders and a due world event are the same for
//!   every runtime, and are asked of the world and the context, not of each.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::Arc;
#[allow(
    clippy::disallowed_types,
    reason = "a driver calls its wake hook from the thread that wakes it, which may be any"
)]
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use compio::runtime::Runtime;

use crate::context::Active;

/// From this many runtimes the run loop keeps the sets instead of asking
/// every runtime at each step. Keeping them costs a little at each wake, so
/// smaller simulations do without.
pub(super) const READY_FROM: usize = 32;

/// The runtimes whose wake hook was called: from any thread.
#[derive(Debug, Default)]
struct Heard {
    any: AtomicBool,
    #[allow(
        clippy::disallowed_types,
        reason = "a driver calls its wake hook from the thread that wakes it, which may be any"
    )]
    who: Mutex<Vec<Active>>,
}

impl Heard {
    fn push(&self, runtime: Active) {
        self.who
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(runtime);
        self.any.store(true, Ordering::Release);
    }
}

/// A set of runtime indices, walked in index order.
#[derive(Debug, Default)]
struct Bits {
    words: Vec<u64>,
    len: usize,
}

impl Bits {
    fn empty(slots: usize) -> Self {
        Self {
            words: vec![0; slots.div_ceil(64)],
            len: 0,
        }
    }

    fn all(slots: usize) -> Self {
        let mut words = vec![u64::MAX; slots.div_ceil(64)];
        if !slots.is_multiple_of(64)
            && let Some(last) = words.last_mut()
        {
            *last = (1u64 << (slots % 64)) - 1;
        }
        Self { words, len: slots }
    }

    fn assign(&mut self, i: usize, on: bool) {
        let (word, bit) = (&mut self.words[i / 64], 1u64 << (i % 64));
        if (*word & bit != 0) != on {
            *word ^= bit;
            if on {
                self.len += 1;
            } else {
                self.len -= 1;
            }
        }
    }

    fn set(&mut self, i: usize) {
        self.assign(i, true);
    }

    fn clear(&mut self, i: usize) {
        self.assign(i, false);
    }

    /// The first index in the set at or after `from`.
    fn next(&self, from: usize) -> Option<usize> {
        let mut word = from / 64;
        let mut bits = self.words.get(word)? & (u64::MAX << (from % 64));
        loop {
            if bits != 0 {
                return Some(word * 64 + bits.trailing_zeros() as usize);
            }
            word += 1;
            bits = *self.words.get(word)?;
        }
    }

    /// The `n`-th index in the set, from 0, which must exist.
    fn nth(&self, mut n: usize) -> usize {
        for (w, &word) in self.words.iter().enumerate() {
            let ones = word.count_ones() as usize;
            if n < ones {
                let mut bits = word;
                for _ in 0..n {
                    bits &= bits - 1;
                }
                return w * 64 + bits.trailing_zeros() as usize;
            }
            n -= ones;
        }
        unreachable!("fewer indices in the set than asked for")
    }
}

/// The sets for one runtime list, the run loop's, rebuilt whenever it
/// changes (a process boots for the first time): its indices change then.
#[derive(Debug)]
pub(super) struct Ready {
    version: u64,
    index: BTreeMap<Active, usize>,
    // Has a task queued.
    tasks: Bits,
    // May need a poll for its driver.
    polls: Bits,
    // Each runtime's first timer deadline as last seen, and the same by
    // deadline.
    deadlines: Vec<Option<Instant>>,
    by_deadline: BTreeSet<(Instant, usize)>,
    // The clock up to which the deadlines passed are in `polls`.
    marked: Option<Instant>,
    heard: Arc<Heard>,
    // What `heard` reported, taken out of its lock to be gone through.
    taken: Vec<Active>,
    // The runtimes given a hook, which is set once and outlives the list.
    hooked: BTreeSet<Active>,
}

impl Ready {
    pub(super) fn new() -> Self {
        Self {
            version: u64::MAX,
            index: BTreeMap::new(),
            tasks: Bits::default(),
            polls: Bits::default(),
            deadlines: Vec::new(),
            by_deadline: BTreeSet::new(),
            marked: None,
            heard: Arc::default(),
            taken: Vec::new(),
            hooked: BTreeSet::new(),
        }
    }

    /// Makes the sets those of `runtimes`, the list of `version`. When the
    /// list changed, they are built again from every runtime, so that no
    /// index carries over to the runtime that has it now.
    pub(super) fn follow(&mut self, version: u64, runtimes: &[(Active, Runtime)]) {
        if version == self.version {
            return;
        }
        self.version = version;
        let len = runtimes.len();
        self.index.clear();
        // Reports from before are covered by the look at every runtime.
        self.heard.any.store(false, Ordering::Release);
        self.heard
            .who
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.tasks = Bits::empty(len);
        self.polls = Bits::all(len);
        self.deadlines = vec![None; len];
        self.by_deadline.clear();
        self.marked = None;
        for (i, (active, rt)) in runtimes.iter().enumerate() {
            self.index.insert(*active, i);
            if self.hooked.insert(*active) {
                let heard = self.heard.clone();
                let active = *active;
                rt.set_wake_hook(Arc::new(move || heard.push(active)));
            }
            self.tasks.assign(i, rt.has_scheduled_tasks());
            self.read_deadline(i, rt);
        }
    }

    /// Takes in what the wake hooks reported since.
    fn take_heard(&mut self, runtimes: &[(Active, Runtime)]) {
        if !self.heard.any.swap(false, Ordering::AcqRel) {
            return;
        }
        std::mem::swap(
            &mut self.taken,
            &mut *self.heard.who.lock().unwrap_or_else(|e| e.into_inner()),
        );
        let mut taken = std::mem::take(&mut self.taken);
        for active in taken.drain(..) {
            if let Some(&i) = self.index.get(&active) {
                self.tasks.assign(i, runtimes[i].1.has_scheduled_tasks());
                self.polls.set(i);
            }
        }
        self.taken = taken;
    }

    /// Runtime `i` was ticked: its tasks were taken, and the futures it
    /// polled may have set timers. Also after the future given to
    /// `block_on` ran, for the timers it set on the root runtime.
    pub(super) fn ran(&mut self, i: usize, rt: &Runtime) {
        self.tasks.assign(i, rt.has_scheduled_tasks());
        self.read_deadline(i, rt);
    }

    fn read_deadline(&mut self, i: usize, rt: &Runtime) {
        let deadline = rt.first_timer_deadline();
        if deadline == self.deadlines[i] {
            return;
        }
        if let Some(old) = self.deadlines[i] {
            self.by_deadline.remove(&(old, i));
        }
        if let Some(new) = deadline {
            self.by_deadline.insert((new, i));
            // The clock has gone by it already: it is due now.
            if self.marked.is_some_and(|marked| new <= marked) {
                self.polls.set(i);
            }
        }
        self.deadlines[i] = deadline;
    }

    /// How many runtimes have tasks queued; see
    /// [`nth_with_task`](Self::nth_with_task).
    pub(super) fn with_tasks(&mut self, runtimes: &[(Active, Runtime)]) -> usize {
        self.take_heard(runtimes);
        self.tasks.len
    }

    /// The `n`-th runtime with tasks queued, in order, of those
    /// [`with_tasks`](Self::with_tasks) counted.
    pub(super) fn nth_with_task(&self, n: usize) -> usize {
        self.tasks.nth(n)
    }

    /// The first runtime after `last` with tasks queued, of those
    /// [`with_tasks`](Self::with_tasks) counted.
    pub(super) fn with_task_after(&self, last: usize) -> Option<usize> {
        self.tasks.next(last + 1)
    }

    /// The first runtime at or after `from` with tasks queued.
    pub(super) fn next_with_task(
        &mut self,
        runtimes: &[(Active, Runtime)],
        from: usize,
    ) -> Option<usize> {
        self.take_heard(runtimes);
        self.tasks.next(from)
    }

    /// The first runtime at or after `from` that needs a poll at `now`, by
    /// `Runtime::needs_poll_at`: for its driver, or for a timer due.
    pub(super) fn next_needing_poll(
        &mut self,
        runtimes: &[(Active, Runtime)],
        from: usize,
        now: Instant,
    ) -> Option<usize> {
        self.take_heard(runtimes);
        if self.marked.is_none_or(|marked| marked < now) {
            // The deadlines the clock went by since the last look.
            let after = match self.marked {
                Some(marked) => Bound::Excluded((marked, usize::MAX)),
                None => Bound::Unbounded,
            };
            let passed = self
                .by_deadline
                .range((after, Bound::Included((now, usize::MAX))));
            for &(_, i) in passed {
                self.polls.set(i);
            }
            self.marked = Some(now);
        }
        let mut at = from;
        while let Some(i) = self.polls.next(at) {
            if runtimes[i].1.needs_poll_at(now) {
                return Some(i);
            }
            self.polls.clear(i);
            at = i + 1;
        }
        None
    }

    /// The least of the runtimes' `current_timeout`: that of the runtime with
    /// the first deadline, which every runtime measures on the one clock.
    pub(super) fn timeout(&mut self, runtimes: &[(Active, Runtime)]) -> Option<Duration> {
        while let Some(&(deadline, i)) = self.by_deadline.first() {
            let rt = &runtimes[i].1;
            if rt.first_timer_deadline() == Some(deadline) {
                return rt.current_timeout();
            }
            self.read_deadline(i, rt);
        }
        None
    }
}

#[cfg(test)]
mod tests;
