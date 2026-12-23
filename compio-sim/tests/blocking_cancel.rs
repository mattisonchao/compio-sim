//! A `spawn_blocking` closure whose process is killed, or whose machine
//! powers off, before it runs never runs, with `--cfg compio_sim`, whether
//! its task was still waiting for it or had given up on it: the process's
//! thread pool dies with it.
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

/// A process gives up on a closure it submitted, then `end` kills it before
/// the closure's turn, which may come before the kill or not, as the seed
/// schedules it. Returns whether the closure ran after the process died: as
/// the process's thread pool dies with it, it must not.
async fn given_up_then(end: fn()) -> bool {
    let dc = machine::add_datacenter();
    let m = machine::add("worker", dc);
    let dead = Arc::new(AtomicBool::new(false));
    let ran_dead = Arc::new(AtomicBool::new(false));
    process::spawn_on(m, "worker", {
        let (dead, ran_dead) = (dead.clone(), ran_dead.clone());
        move || {
            let (dead, ran_dead) = (dead.clone(), ran_dead.clone());
            async move {
                let op = compio::driver::op::Asyncify::new({
                    let (dead, ran_dead) = (dead.clone(), ran_dead.clone());
                    move || {
                        ran_dead.store(dead.load(Ordering::SeqCst), Ordering::SeqCst);
                        compio::BufResult(Ok(0), ())
                    }
                });
                // Submitted, given up on at once, and the process dies in the
                // same poll, before the driver runs again.
                let mut given_up = Box::pin(compio::runtime::submit(op));
                std::future::poll_fn(|cx| {
                    assert!(given_up.as_mut().poll(cx).is_pending());
                    std::task::Poll::Ready(())
                })
                .await;
                drop(given_up);
                dead.store(true, Ordering::SeqCst);
                end();
            }
        }
    });
    sleep(Duration::from_millis(10)).await;
    assert!(
        dead.load(Ordering::SeqCst),
        "the process did not reach its end"
    );
    ran_dead.load(Ordering::SeqCst)
}

#[compio_sim::test]
async fn a_closure_given_up_never_runs_after_its_process_is_killed() {
    assert!(!given_up_then(|| process::kill(process::current().unwrap())).await);
}

#[compio_sim::test]
async fn a_closure_given_up_never_runs_after_its_machine_powers_off() {
    assert!(!given_up_then(|| machine::kill(machine::current().unwrap())).await);
}
