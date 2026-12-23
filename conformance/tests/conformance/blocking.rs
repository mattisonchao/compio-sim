//! `spawn_blocking` closures and their tasks.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use compio_sim_conformance::conformance;

/// Appends the digit `n` to the digits `log` holds, in the order called; the
/// closures that call it never run at once.
fn push(log: &AtomicU32, n: u32) {
    log.store(log.load(Ordering::SeqCst) * 10 + n, Ordering::SeqCst);
}

conformance! {
    /// Pins: a blocking closure its task submitted runs although the task is dropped before it completes; only its result is lost.
    async fn a_submitted_blocking_closure_runs_after_its_task_is_dropped() {
        let log = Arc::new(AtomicU32::new(0));
        let l = log.clone();
        let task = compio::runtime::spawn(async move {
            compio::runtime::spawn_blocking(move || push(&l, 1)).await.unwrap();
        });
        // Let the task run and submit its closure, then drop it.
        compio::time::sleep(Duration::ZERO).await;
        compio::runtime::spawn(async {}).await.unwrap();
        drop(task);
        compio::time::sleep(Duration::from_millis(50)).await;
        let l = log.clone();
        compio::runtime::spawn_blocking(move || push(&l, 2)).await.unwrap();
        assert_eq!(log.load(Ordering::SeqCst), 12);
    }
}
