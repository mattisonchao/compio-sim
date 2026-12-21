//! The waker of the future passed to [`Sim::block_on`](super::Sim::block_on).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Wake, Waker};

#[cfg(doc)]
use super::Sim;

/// Wakes the future passed to [`Sim::block_on`], which is polled directly
/// rather than spawned.
pub(super) struct RootWake {
    pub(super) woken: AtomicBool,
    // Wakes from other threads must also interrupt a driver waiting for I/O.
    pub(super) driver: Waker,
}

impl RootWake {
    pub(super) fn is_woken(&self) -> bool {
        self.woken.load(Ordering::Acquire)
    }
}

impl Wake for RootWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if !self.woken.swap(true, Ordering::AcqRel) {
            self.driver.wake_by_ref();
        }
    }
}
