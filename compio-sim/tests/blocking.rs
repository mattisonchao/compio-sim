//! Blocking closures with the simulated I/O backend: they run on the
//! simulation thread, outside of the driver, so they may submit operations
//! and spawn tasks, and they replay like the rest of the run.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::cell::RefCell;
use std::time::Duration;

use compio::runtime::{JoinHandle, Runtime};
use compio_sim::runner;

thread_local! {
    // What the closure started, handed back to the task that spawned it: the
    // handles are not `Send`, and the closure runs on this thread anyway.
    static STARTED: RefCell<Option<(JoinHandle<u64>, JoinHandle<u64>)>> =
        const { RefCell::new(None) };
    // The closures that ran, in order.
    static RAN: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

fn checked(seeds: u64) -> runner::Config {
    runner::Config::default()
        .seeds(0..seeds)
        .check_determinism(true)
}

/// A blocking closure that queues blocking work of its own, spawns a task
/// that sleeps and draws, and then uses the runtime's driver directly:
/// `flush` submits what is queued, and `waker` reads the driver. Both
/// borrow the driver, which the closure used to run inside of.
async fn closure_submits_and_spawns() {
    let outer = compio::runtime::spawn_blocking(|| {
        let nested = compio::runtime::spawn_blocking(|| 2);
        let spawned = compio::runtime::spawn(async {
            compio::time::sleep(Duration::from_millis(compio_sim::rand::below(100))).await;
            compio_sim::rand::below(1000)
        });
        Runtime::with_current(|rt| {
            rt.flush();
            drop(rt.waker());
        });
        STARTED.set(Some((nested, spawned)));
        1
    })
    .await
    .expect("the closure returns");
    assert_eq!(outer, 1);
    let (nested, spawned) = STARTED.take().expect("the closure ran");
    assert_eq!(nested.await.expect("the nested closure returns"), 2);
    assert!(spawned.await.expect("the spawned task finishes") < 1000);
}

#[test]
fn a_blocking_closure_can_submit_and_spawn() {
    checked(16).run("blocking_submits_and_spawns", closure_submits_and_spawns);
}

#[test]
fn blocking_closures_replay_with_other_tasks() {
    checked(16).run("blocking_with_tasks", || async {
        let tasks: Vec<_> = (0..4)
            .map(|i| {
                compio::runtime::spawn(async move {
                    compio::time::sleep(Duration::from_millis(compio_sim::rand::below(3))).await;
                    compio::runtime::spawn_blocking(move || {
                        // Spawning from inside the closure, as a pool thread
                        // could not: the task runs on this runtime.
                        compio::runtime::spawn(async {}).detach();
                        Runtime::with_current(Runtime::flush);
                        RAN.with_borrow_mut(|ran| ran.push(i));
                    })
                    .await
                    .expect("the closure returns");
                })
            })
            .collect();
        for task in tasks {
            task.await.expect("the task finishes");
        }
        let mut ran = RAN.take();
        ran.sort_unstable();
        assert_eq!(ran, vec![0, 1, 2, 3]);
    });
}
