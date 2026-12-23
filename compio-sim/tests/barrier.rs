//! Barriers: pausing the code under test at a named point and resuming it
//! from the test, with `--cfg compio_sim`.
#![cfg(compio_sim)]

use std::cell::{Cell, RefCell};
use std::io;
use std::rc::Rc;
use std::time::Duration;

use compio::time::{sleep, timeout};
use compio_sim::barrier::Barrier;
use compio_sim::{Builder, Trace, machine, on_fresh_thread, process, time};
use compio_sim_buggify::barrier;

/// What a writer did: the entries it appended, and those it acked or failed.
#[derive(Default)]
struct Log {
    appended: RefCell<Vec<u32>>,
    acked: RefCell<Vec<u32>>,
    failed: RefCell<Vec<u32>>,
}

/// Appends `entry`, stops at the barrier `after-append`, then acks it.
async fn write(log: &Log, entry: u32) {
    log.appended.borrow_mut().push(entry);
    match barrier("after-append").await {
        Ok(()) => log.acked.borrow_mut().push(entry),
        Err(_) => log.failed.borrow_mut().push(entry),
    }
}

/// A task in another process stops at the barrier; the test sees the state
/// it left there and resumes it.
#[compio_sim::test]
async fn a_task_pauses_until_the_test_resumes_it() {
    let log = Rc::new(Log::default());
    let barrier = Barrier::new("after-append");
    let dc = machine::add_datacenter();
    let m = machine::add("writer", dc);
    let writer = process::spawn_on(m, "writer", {
        let log = log.clone();
        move || {
            let log = log.clone();
            async move { write(&log, 1).await }
        }
    });

    let paused = barrier.wait().await;
    assert_eq!(paused.process(), Some(writer));
    assert_eq!(barrier.reached(), 1);
    assert_eq!(*log.appended.borrow(), [1]);
    // However long the test looks, the writer stays paused.
    sleep(Duration::from_secs(10)).await;
    assert!(log.acked.borrow().is_empty());

    paused.resume();
    sleep(Duration::from_millis(1)).await;
    assert_eq!(*log.acked.borrow(), [1]);
}

/// The test can fail the paused task, or let it go on after a delay.
#[compio_sim::test]
async fn a_paused_task_can_fail_or_go_on_later() {
    let log = Rc::new(Log::default());
    let barrier = Barrier::new("after-append");
    for entry in [1, 2] {
        let log = log.clone();
        compio::runtime::spawn(async move { write(&log, entry).await }).detach();
    }
    barrier
        .wait()
        .await
        .fail(io::Error::other("injected by the test"));
    let later = barrier.wait().await;
    let resumed = time::elapsed();
    later.resume_after(Duration::from_secs(5));
    sleep(Duration::from_secs(4)).await;
    // The seed decides which task reached the barrier first.
    let order = log.appended.borrow().clone();
    assert_eq!(*log.failed.borrow(), [order[0]]);
    assert!(log.acked.borrow().is_empty(), "acked before its delay");
    sleep(Duration::from_secs(2)).await;
    assert_eq!(*log.acked.borrow(), [order[1]]);
    assert!(time::elapsed() >= resumed + Duration::from_secs(5));
}

/// Tasks are handed to the test in the order they reached the barrier,
/// and each goes on when the test resumes it.
#[compio_sim::test]
async fn several_tasks_wait_at_one_barrier() {
    let log = Rc::new(Log::default());
    let barrier = Barrier::new("after-append");
    for entry in 1..=3 {
        let log = log.clone();
        compio::runtime::spawn(async move {
            sleep(Duration::from_millis(u64::from(entry))).await;
            write(&log, entry).await;
        })
        .detach();
    }
    let mut paused = Vec::new();
    for _ in 1..=3 {
        paused.push(barrier.wait().await);
    }
    assert_eq!(*log.appended.borrow(), [1, 2, 3]);
    assert!(log.acked.borrow().is_empty());
    // Resume them last first: they ack in that order.
    while let Some(p) = paused.pop() {
        p.resume();
        sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(*log.acked.borrow(), [3, 2, 1]);
    assert_eq!(barrier.reached(), 3);
}

/// A barrier no task reaches never hands one out; other names, and the
/// barrier once it is dropped, do not pause anything.
#[compio_sim::test]
async fn a_barrier_that_never_fires() {
    let barrier = Barrier::new("never");
    let log = Log::default();
    write(&log, 1).await;
    assert_eq!(*log.acked.borrow(), [1], "an unregistered name paused");
    assert!(
        timeout(Duration::from_secs(60), barrier.wait())
            .await
            .is_err()
    );
    assert_eq!(barrier.reached(), 0);

    let other = Barrier::new("after-append");
    drop(other);
    let start = time::elapsed();
    write(&log, 2).await;
    assert_eq!(*log.acked.borrow(), [1, 2], "a dropped barrier paused");
    assert_eq!(time::elapsed(), start);
}

/// Dropping a barrier resumes the tasks paused at it that the test has not
/// taken.
#[compio_sim::test]
async fn dropping_a_barrier_resumes_its_tasks() {
    let log = Rc::new(Log::default());
    let barrier = Barrier::new("after-append");
    let done = Rc::new(Cell::new(false));
    compio::runtime::spawn({
        let (log, done) = (log.clone(), done.clone());
        async move {
            write(&log, 1).await;
            done.set(true);
        }
    })
    .detach();
    sleep(Duration::from_secs(1)).await;
    assert_eq!(barrier.reached(), 1);
    assert!(!done.get());
    drop(barrier);
    sleep(Duration::from_millis(1)).await;
    assert!(done.get());
    assert_eq!(*log.acked.borrow(), [1]);
}

/// The trace of a run of tasks that sleep random times, with or without a
/// `barrier` call (and no barrier registered) in between.
fn trace_with(seed: u64, call_barrier: bool) -> Trace {
    on_fresh_thread(move || {
        let mut sim = Builder::new()
            .seed(seed)
            .check_determinism(true)
            .build()
            .unwrap();
        sim.block_on(async move {
            let tasks: Vec<_> = (0..4)
                .map(|_| {
                    compio::runtime::spawn(async move {
                        for _ in 0..4 {
                            sleep(Duration::from_millis(compio_sim::rand::below(50))).await;
                            if call_barrier {
                                barrier("unregistered").await.unwrap();
                            }
                        }
                    })
                })
                .collect();
            for task in tasks {
                task.await.unwrap();
            }
        })
        .unwrap();
        sim.trace()
    })
}

/// A barrier that no test registered changes nothing: the run has the
/// trace it has without the call.
#[test]
fn an_unregistered_barrier_leaves_the_run_unchanged() {
    for seed in 0..8 {
        let without = trace_with(seed, false);
        let with = trace_with(seed, true);
        assert_eq!(without.first_divergence(&with), None, "seed {seed}");
        assert_eq!(without.digest(), with.digest(), "seed {seed}");
    }
}

/// A task that stops waiting at the barrier, because its process was killed
/// or its future dropped, is no longer paused there: the test is handed
/// only tasks that still wait.
#[compio_sim::test]
async fn a_task_gone_from_the_barrier_is_not_handed_out() {
    let log = Rc::new(Log::default());
    let barrier = Barrier::new("after-append");
    let dc = machine::add_datacenter();
    let m = machine::add("writer", dc);
    let writer = process::spawn_on(m, "writer", {
        let log = log.clone();
        move || {
            let log = log.clone();
            async move { write(&log, 1).await }
        }
    });
    // One more gives up on the barrier after a while.
    compio::runtime::spawn(async {
        timeout(
            Duration::from_millis(5),
            compio_sim_buggify::barrier("after-append"),
        )
        .await
    })
    .detach();
    sleep(Duration::from_millis(10)).await;
    assert_eq!(barrier.reached(), 2);
    process::kill(writer);
    sleep(Duration::from_millis(1)).await;
    let log2 = log.clone();
    compio::runtime::spawn(async move { write(&log2, 3).await }).detach();
    let paused = timeout(Duration::from_secs(1), barrier.wait())
        .await
        .unwrap();
    assert_eq!(paused.process(), None);
    assert_eq!(barrier.reached(), 3);
    paused.resume();
    sleep(Duration::from_millis(1)).await;
    assert_eq!(*log.acked.borrow(), [3]);
}

/// Two tasks of the test may wait at one barrier at once: each is handed
/// a task.
#[compio_sim::test]
async fn two_waiters_each_get_a_task() {
    let barrier = Rc::new(Barrier::new("after-append"));
    let got = Rc::new(Cell::new(0));
    for _ in 0..2 {
        let (barrier, got) = (barrier.clone(), got.clone());
        compio::runtime::spawn(async move {
            barrier.wait().await.resume();
            got.set(got.get() + 1);
        })
        .detach();
    }
    sleep(Duration::from_millis(1)).await;
    let log = Rc::new(Log::default());
    for entry in [1, 2] {
        let log = log.clone();
        compio::runtime::spawn(async move { write(&log, entry).await }).detach();
    }
    sleep(Duration::from_secs(1)).await;
    assert_eq!(got.get(), 2);
    assert_eq!(log.acked.borrow().len(), 2);
}
