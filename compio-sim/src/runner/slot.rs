//! Limits how many seeds run at once, over every sweep in the process.

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

/// Seeds running now in the whole process, over every sweep.
// Sweeps run on the threads of the test harness, so the count is shared
// between threads.
static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// How long a sweep's extra worker waits before it looks for a free slot
/// again.
pub(super) const SLOT_POLL: Duration = Duration::from_millis(5);

/// The number of seeds a sweep runs at once unless told otherwise.
pub(super) const DEFAULT_JOBS: usize = 1;

/// The seeds to run at once for `jobs`, where 0 means one per CPU.
pub(super) fn jobs_for(jobs: usize) -> usize {
    if jobs == 0 {
        thread::available_parallelism().map_or(1, NonZeroUsize::get)
    } else {
        jobs
    }
}

/// A slot in [`RUNNING`], given back on drop.
pub(super) struct Slot;

impl Slot {
    /// Takes a slot whatever the count, for the one worker every sweep has.
    pub(super) fn take() -> Self {
        RUNNING.fetch_add(1, Ordering::AcqRel);
        Self
    }

    /// Takes a slot if fewer than `limit` seeds are running.
    pub(super) fn try_take(limit: usize) -> Option<Self> {
        let mut running = RUNNING.load(Ordering::Acquire);
        while running < limit {
            match RUNNING.compare_exchange_weak(
                running,
                running + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self),
                Err(now) => running = now,
            }
        }
        None
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        RUNNING.fetch_sub(1, Ordering::AcqRel);
    }
}
