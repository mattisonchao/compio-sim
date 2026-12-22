//! The determinism check: wake-order tracing, the divergence report and the
//! warm-up run.
#![allow(
    clippy::disallowed_methods,
    reason = "checks the runner's failure message"
)]

use std::cell::RefCell;
use std::future::poll_fn;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Poll, Waker};
use std::time::Duration;

use compio_sim::{Builder, Event, runner};

/// Runs `body` for seed 0 with the determinism check and returns the
/// message the runner fails with.
fn check_fails<F, Fut>(name: &str, config: runner::Config, body: F) -> String
where
    F: Fn() -> Fut + Sync,
    Fut: Future<Output = ()>,
{
    let payload =
        catch_unwind(AssertUnwindSafe(|| config.run(name, body))).expect_err("the two runs differ");
    payload
        .downcast_ref::<String>()
        .cloned()
        .expect("the runner panics with a String")
}

fn checked() -> runner::Config {
    runner::Config::default()
        .seeds(0..1)
        .check_determinism(true)
}

/// Lets the other tasks run once.
async fn yield_once() {
    let mut yielded = false;
    poll_fn(|cx| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await;
}

/// Three tasks each wait for a signal; the root then signals them in
/// `order`. Nothing else differs between orders: no draw, no time.
async fn wake_three_in(order: [usize; 3]) {
    let wakers: Rc<RefCell<[Option<Waker>; 3]>> = Rc::default();
    let signalled: Rc<RefCell<[bool; 3]>> = Rc::default();
    let tasks: Vec<_> = (0..3)
        .map(|i| {
            let (wakers, signalled) = (wakers.clone(), signalled.clone());
            compio::runtime::spawn(poll_fn(move |cx| {
                if signalled.borrow()[i] {
                    Poll::Ready(())
                } else {
                    wakers.borrow_mut()[i] = Some(cx.waker().clone());
                    Poll::Pending
                }
            }))
        })
        .collect();
    while wakers.borrow().iter().any(Option::is_none) {
        yield_once().await;
    }
    for i in order {
        signalled.borrow_mut()[i] = true;
        let waker = wakers.borrow_mut()[i].take().expect("waiting");
        waker.wake();
    }
    for task in tasks {
        task.await.expect("the task finishes");
    }
}

#[test]
fn a_different_wake_order_fails_at_the_first_differing_wake() {
    static RUNS: AtomicU64 = AtomicU64::new(0);
    let message = check_fails("wake_order", checked(), || async {
        let order = if RUNS.fetch_add(1, Ordering::Relaxed) == 0 {
            [0, 1, 2]
        } else {
            [2, 1, 0]
        };
        wake_three_in(order).await;
    });
    assert!(
        message.contains("first run: wake task") && message.contains("second run: wake task"),
        "the report names the first differing wake: {message}"
    );
    assert!(
        message.contains("runnable on the root runtime after it"),
        "the report shows the runnable tasks: {message}"
    );
    assert!(
        message.contains("in the future passed to block_on"),
        "the report names who woke the task: {message}"
    );
    assert!(
        !message.contains("end of trace"),
        "unexpected message: {message}"
    );
    #[cfg(compio_sim)]
    assert!(
        message.contains(" (spawned at compio-sim/tests/determinism.rs:"),
        "the report names where the runnable tasks were spawned: {message}"
    );
}

#[test]
fn the_same_wake_order_passes() {
    checked()
        .seeds(0..8)
        .run("same_wake_order", || wake_three_in([2, 0, 1]));
}

#[test]
fn wakes_are_traced_only_under_the_check() {
    let wakes = |check: bool| {
        // Each on a fresh thread, as two simulations on one thread would
        // share its hash keys.
        let trace = compio_sim::on_fresh_thread(|| {
            let mut sim = Builder::new().check_determinism(check).build().unwrap();
            sim.block_on(wake_three_in([0, 1, 2])).unwrap();
            sim.trace()
        });
        trace
            .events()
            .iter()
            .filter(|event| matches!(event, Event::Wake { .. } | Event::Poll { .. }))
            .count()
    };
    assert_eq!(wakes(false), 0);
    assert!(wakes(true) >= 6, "three spawns and three wakes");
}

/// Draws once more in the first run of the process, as code that sets up
/// process-wide state lazily would.
async fn lazy_setup_then_draw(done: &'static AtomicBool) {
    let task = compio::runtime::spawn(async move {
        if !done.swap(true, Ordering::Relaxed) {
            let _calibration = compio_sim::rand::u64();
        }
        compio::time::sleep(Duration::from_millis(compio_sim::rand::below(10))).await;
    });
    task.await.expect("the task finishes");
}

#[test]
fn lazy_state_fails_the_check_with_the_task_and_site() {
    static DONE: AtomicBool = AtomicBool::new(false);
    let message = check_fails("lazy_state", checked(), || lazy_setup_then_draw(&DONE));
    assert!(
        message.contains("draw user random value"),
        "unexpected message: {message}"
    );
    assert!(
        message.contains("in task ") && message.contains("on the root runtime"),
        "the report names the task: {message}"
    );
    assert!(
        message.contains("tests/determinism.rs:"),
        "the report names the call site: {message}"
    );
    assert!(
        message.contains("before it, in both runs:"),
        "the report shows the events before: {message}"
    );
}

#[test]
fn a_warm_up_run_makes_lazy_state_before_the_seeds() {
    static DONE: AtomicBool = AtomicBool::new(false);
    checked()
        .seeds(0..4)
        .warm_up(true)
        .run("lazy_state_warmed_up", || lazy_setup_then_draw(&DONE));
}

#[test]
fn the_report_explains_a_hand_built_comparison() {
    let trace = |extra: bool| {
        compio_sim::on_fresh_thread(|| {
            let mut sim = Builder::new()
                .seed(3)
                .check_determinism(true)
                .build()
                .unwrap();
            sim.block_on(async {
                if extra {
                    let _ = compio_sim::rand::u64();
                }
                let _ = compio_sim::rand::below(5);
            })
            .unwrap();
            sim.trace()
        })
    };
    let (first, second) = (trace(false), trace(true));
    let report = first.divergence_report(&second).expect("the traces differ");
    assert_eq!(
        report.divergence(),
        first.first_divergence(&second).unwrap()
    );
    let text = report.to_string();
    assert!(
        text.starts_with(&report.divergence().to_string()),
        "the first line is the divergence: {text}"
    );
    assert!(
        text.contains("in the future passed to block_on, at"),
        "the report names the root future and the site: {text}"
    );
    assert_eq!(first.divergence_report(&first), None);
}

/// The trace of a process whose main task spawns a task on core 1; the
/// task on core 1 draws once more with `extra_on_core`, and the main task
/// with `extra_in_main`.
#[cfg(compio_sim)]
fn process_draws(extra_in_main: bool, extra_on_core: bool) -> compio_sim::Trace {
    compio_sim::on_fresh_thread(move || {
        let mut sim = Builder::new()
            .seed(5)
            .check_determinism(true)
            .build()
            .unwrap();
        sim.block_on(async move {
            compio_sim::process::Builder::new("worker")
                .cores(2)
                .spawn(move || async move {
                    let task = compio_sim::process::spawn_on_core(1, async move {
                        if extra_on_core {
                            let _ = compio_sim::rand::u64();
                        }
                        let _ = compio_sim::rand::below(5);
                    });
                    task.await.expect("the task finishes");
                    if extra_in_main {
                        let _ = compio_sim::rand::u64();
                    }
                    let _ = compio_sim::rand::below(5);
                });
            compio::time::sleep(Duration::from_secs(1)).await;
        })
        .unwrap();
        sim.trace()
    })
}

#[cfg(compio_sim)]
#[test]
fn the_report_names_where_tasks_were_spawned() {
    // Every task here was spawned from this file, through compio-sim's
    // wrappers: no report names a site inside compio-sim.
    let named_here = |text: &str| {
        text.contains("spawned at compio-sim/tests/determinism.rs:")
            && !text.contains("spawned at compio-sim/src/")
    };
    let report = |main: bool, core: bool| {
        process_draws(false, false)
            .divergence_report(&process_draws(main, core))
            .expect("the traces differ")
            .to_string()
    };

    let on_core = report(false, true);
    assert!(
        on_core.contains("on process 0, core 1, spawned at"),
        "the draw names the spawn_on_core task: {on_core}"
    );
    assert!(named_here(&on_core), "{on_core}");

    let in_main = report(true, false);
    assert!(
        in_main.contains("on process 0, core 0, spawned at"),
        "the draw names the main task: {in_main}"
    );
    assert!(named_here(&in_main), "{in_main}");
}

#[cfg(compio_sim)]
#[test]
fn spawn_sites_do_not_change_the_trace() {
    // A spawn site is not an event: the same run gives the same events and
    // digest whether it is spawned from one line or another.
    fn here() -> compio::runtime::JoinHandle<()> {
        compio::runtime::spawn(yield_once())
    }
    fn there() -> compio::runtime::JoinHandle<()> {
        compio::runtime::spawn(yield_once())
    }
    let trace = |spawn: fn() -> compio::runtime::JoinHandle<()>| {
        compio_sim::on_fresh_thread(move || {
            let mut sim = Builder::new()
                .seed(2)
                .check_determinism(true)
                .build()
                .unwrap();
            sim.block_on(async move {
                spawn().await.expect("the task finishes");
            })
            .unwrap();
            sim.trace()
        })
    };
    let (first, second) = (trace(here), trace(there));
    assert_eq!(first, second);
    assert_eq!(first.digest(), second.digest());
    assert_eq!(first.divergence_report(&second), None);
}
