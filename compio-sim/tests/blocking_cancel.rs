//! A `spawn_blocking` closure that its op handed to the blocking pool runs
//! although the op is cancelled, as on the thread pool; one whose process is
//! killed before it runs does not, with `--cfg compio_sim`.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use compio::time::sleep;
use compio_sim::{machine, process};

type Log = Arc<AtomicU32>;

/// Appends the digit `n` to the digits `log` holds, in the order called; the
/// closures that call it never run at once.
fn push(log: &AtomicU32, n: u32) {
    log.store(log.load(Ordering::SeqCst) * 10 + n, Ordering::SeqCst);
}

/// A task that pushes `n` to `log` from a blocking closure.
fn push_later(log: &Log, n: u32) -> compio::runtime::JoinHandle<()> {
    let log = log.clone();
    compio::runtime::spawn(async move {
        compio::runtime::spawn_blocking(move || push(&log, n))
            .await
            .unwrap();
    })
}

/// The killed process's closure, queued when the kill comes, never runs.
#[compio_sim::test]
async fn a_killed_process_runs_no_queued_closure() {
    let log = Log::default();
    let dc = machine::add_datacenter();
    let m = machine::add("worker", dc);
    let started = Arc::new(AtomicBool::new(false));
    let worker = process::spawn_on(m, "worker", {
        let (log, started) = (log.clone(), started.clone());
        move || {
            let (log, started) = (log.clone(), started.clone());
            async move {
                started.store(true, Ordering::SeqCst);
                compio::runtime::spawn_blocking(move || push(&log, 1))
                    .await
                    .unwrap();
            }
        }
    });
    // Kill it right after its main task submits the closure.
    while !started.load(Ordering::SeqCst) {
        compio::runtime::spawn(async {}).await.unwrap();
    }
    process::kill(worker);
    sleep(Duration::from_millis(10)).await;
    push_later(&log, 2).await.unwrap();
    assert_eq!(log.load(Ordering::SeqCst), 2);
}
