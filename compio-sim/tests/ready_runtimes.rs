//! A simulation with many runtimes: from 32 on, the run loop keeps the
//! runtimes that may have work in sets instead of asking every one at each
//! step. These run the cases where that could differ above it, and below it
//! where the answer must be the same.
#![cfg(all(compio_sim, target_os = "linux"))]
#![allow(
    clippy::disallowed_methods,
    reason = "busy-waits on the real clock functions inside a simulation"
)]

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use compio_sim::time::{self, ClockSpin};
use compio_sim::{Builder, Error, LivelockCause, machine, process};

/// More processes than the run loop asks one by one.
const MANY: usize = 40;

/// Starts `n` processes that sleep for an hour.
fn idle_processes(n: usize) {
    for i in 0..n {
        process::spawn(format!("idle{i}"), || async {
            compio::time::sleep(Duration::from_secs(3600)).await;
        });
    }
}

/// Reads the clock until it passes `start + wait`, never yielding.
fn spin_for(wait: Duration) {
    let start = Instant::now();
    while Instant::now() < start + wait {}
}

fn spinning(seed: u64) -> compio_sim::Sim {
    Builder::new()
        .seed(seed)
        .clock_spin(
            ClockSpin::default()
                .threshold(10)
                .step(Duration::from_millis(1))
                .limit(None),
        )
        .build()
        .unwrap()
}

/// A process spins the clock inside its poll from 10 ms to past 20 ms,
/// where another's timer falls. With the spinner first in the list, the
/// timer it made due is found in the same pass, so both tasks become
/// runnable together and the seed orders them; with the sleeper first, the
/// pass has gone past it, so the spinner's task runs first. `idle` more
/// processes come after both.
fn spin_past_a_timer(seed: u64, spinner_first: bool, idle: usize) -> Vec<&'static str> {
    let order: Rc<RefCell<Vec<&'static str>>> = Rc::default();
    let mut sim = spinning(seed);
    let log = order.clone();
    sim.block_on(async move {
        let spinner = log.clone();
        let spin = move || {
            let log = spinner.clone();
            async move {
                compio::time::sleep(Duration::from_millis(10)).await;
                compio::runtime::spawn_blocking(|| spin_for(Duration::from_millis(50)))
                    .await
                    .unwrap();
                log.borrow_mut().push("spinner");
            }
        };
        let sleeper = log.clone();
        let sleep = move || {
            let log = sleeper.clone();
            async move {
                compio::time::sleep(Duration::from_millis(20)).await;
                log.borrow_mut().push("sleeper");
            }
        };
        if spinner_first {
            process::spawn("spinner", spin);
            process::spawn("sleeper", sleep);
        } else {
            process::spawn("sleeper", sleep);
            process::spawn("spinner", spin);
        }
        idle_processes(idle);
        compio::time::sleep(Duration::from_secs(1)).await;
    })
    .unwrap();
    order.take()
}

fn orders(spinner_first: bool, idle: usize) -> Vec<Vec<&'static str>> {
    (0..16)
        .map(|seed| spin_past_a_timer(seed, spinner_first, idle))
        .collect()
}

#[test]
fn a_poll_that_makes_a_later_runtime_due_is_followed_in_the_same_pass() {
    for idle in [0, MANY] {
        let orders = orders(true, idle);
        assert!(orders.iter().all(|order| order.len() == 2), "{orders:?}");
        assert!(
            orders.iter().any(|order| order[0] == "sleeper"),
            "with {idle} more: the timer was never found in the spinner's pass: {orders:?}"
        );
        assert!(
            orders.iter().any(|order| order[0] == "spinner"),
            "with {idle} more: {orders:?}"
        );
    }
}

#[test]
fn a_poll_that_makes_an_earlier_runtime_due_waits_for_the_next_pass() {
    for idle in [0, MANY] {
        for order in orders(false, idle) {
            assert_eq!(order, ["spinner", "sleeper"], "with {idle} more");
        }
    }
}

#[test]
fn an_endless_spin_fails_the_run_among_many_runtimes() {
    let mut sim = Builder::new().seed(3).build().unwrap();
    let err = sim
        .block_on(async {
            idle_processes(MANY);
            process::spawn("spinner", || async {
                compio::time::sleep(Duration::from_millis(1)).await;
                loop {
                    std::hint::black_box(Instant::now());
                }
            });
            compio::time::sleep(Duration::from_secs(1)).await;
        })
        .unwrap_err();
    assert!(
        matches!(
            err,
            Error::Livelock {
                cause: LivelockCause::ClockSpin,
                ..
            }
        ),
        "{err:?}"
    );
}

/// A process that boots after the others, on a machine that was down, comes
/// before them in the run loop's list, which moves every runtime after it.
/// A timer set before, and the late process's own work, still run on time.
#[test]
fn a_process_booting_late_moves_the_others_and_nothing_is_lost() {
    let log: Rc<RefCell<Vec<(&'static str, Duration)>>> = Rc::default();
    let mut sim = Builder::new().seed(5).build().unwrap();
    let l = log.clone();
    sim.block_on(async move {
        let dc = machine::add_datacenter();
        let down = machine::add("down", dc);
        machine::kill(down);
        let late = l.clone();
        process::spawn_on(down, "late", move || {
            let log = late.clone();
            async move {
                log.borrow_mut().push(("late boots", time::elapsed()));
                compio::time::sleep(Duration::from_millis(5)).await;
                log.borrow_mut().push(("late slept", time::elapsed()));
            }
        });
        idle_processes(MANY);
        let timer = l.clone();
        process::spawn("timer", move || {
            let log = timer.clone();
            async move {
                compio::time::sleep(Duration::from_millis(10)).await;
                log.borrow_mut().push(("timer", time::elapsed()));
            }
        });
        compio::time::sleep(Duration::from_millis(2)).await;
        machine::reboot(down);
        compio::time::sleep(Duration::from_millis(50)).await;
    })
    .unwrap();
    assert_eq!(
        *log.borrow(),
        [
            ("late boots", Duration::from_millis(2)),
            ("late slept", Duration::from_millis(7)),
            ("timer", Duration::from_millis(10)),
        ]
    );
}

/// A process restarted on its machine gets its main spawned on the runtime
/// it had, from outside that runtime's tick.
#[test]
fn a_restarted_process_runs_again_among_many_runtimes() {
    let log: Rc<RefCell<Vec<Duration>>> = Rc::default();
    let mut sim = Builder::new().seed(6).build().unwrap();
    let l = log.clone();
    sim.block_on(async move {
        let dc = machine::add_datacenter();
        let m = machine::add("m", dc);
        idle_processes(MANY);
        let starts = l.clone();
        process::spawn_on(m, "restarted", move || {
            let log = starts.clone();
            async move {
                log.borrow_mut().push(time::elapsed());
                compio::time::sleep(Duration::from_secs(3600)).await;
            }
        });
        compio::time::sleep(Duration::from_millis(3)).await;
        machine::reboot(m);
        compio::time::sleep(Duration::from_millis(3)).await;
    })
    .unwrap();
    assert_eq!(
        *log.borrow(),
        [Duration::ZERO, Duration::from_millis(3)],
        "started, and started again at the reboot"
    );
}

/// A task's panic that nobody reads waits for the next tick to fail the
/// run, ticking a runtime with nothing queued if need be: here, before
/// time moves on to a process's timer.
#[test]
fn a_panic_left_for_the_next_tick_fails_the_run_before_time_moves() {
    let log: Rc<RefCell<Vec<&'static str>>> = Rc::default();
    let l = log.clone();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let mut sim = Builder::new().seed(7).build().unwrap();
        sim.block_on(async move {
            idle_processes(MANY);
            let late = l.clone();
            process::spawn("late", move || {
                let log = late.clone();
                async move {
                    compio::time::sleep(Duration::from_millis(500)).await;
                    log.borrow_mut().push("late");
                }
            });
            let task = compio::runtime::spawn(async { panic!("nobody reads this") });
            while !task.is_finished() {
                compio::time::sleep(Duration::from_millis(1)).await;
            }
            // Dropped unread: the panic fails the run at the next tick.
            drop(task);
            compio::time::sleep(Duration::from_secs(1)).await;
        })
    }));
    assert!(result.is_err(), "the panic failed the run");
    assert!(
        log.borrow().is_empty(),
        "before the process's timer: {log:?}"
    );
}

thread_local! {
    // An op future that one runtime polled, for other code to drop.
    static STASH: RefCell<Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>>> =
        const { RefCell::new(None) };
}

/// Starts a UDP receive that never completes, so that its op is pending on
/// the current runtime's driver, and leaves its future in `STASH`.
async fn stash_a_pending_receive() {
    let sock = compio::net::UdpSocket::bind("0.0.0.0:0").await.unwrap();
    let mut fut: std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> = Box::pin(async move {
        let _ = sock.recv_from(vec![0u8; 8]).await;
    });
    std::future::poll_fn(|cx| {
        assert!(fut.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    STASH.with(|s| *s.borrow_mut() = Some(fut));
}

/// A blocking closure, which runs inside its runtime's poll, drops a pending
/// op: the cancel waits for the next tick to be looked at.
#[test]
fn an_op_cancelled_inside_a_poll_is_looked_at_by_the_next_tick() {
    let log: Rc<RefCell<Vec<Duration>>> = Rc::default();
    let mut sim = Builder::new().seed(8).build().unwrap();
    let l = log.clone();
    sim.block_on(async move {
        idle_processes(MANY);
        let done = l.clone();
        process::spawn("dropper", move || {
            let log = done.clone();
            async move {
                stash_a_pending_receive().await;
                compio::runtime::spawn_blocking(|| STASH.with(|s| drop(s.borrow_mut().take())))
                    .await
                    .unwrap();
                log.borrow_mut().push(time::elapsed());
            }
        });
        compio::time::sleep(Duration::from_millis(10)).await;
    })
    .unwrap();
    assert_eq!(*log.borrow(), [Duration::ZERO]);
}

/// The future of an op one runtime polled is dropped by the future given to
/// `block_on`, on the root runtime: the op's own driver has a cancel to
/// deliver, though none of its tasks was woken.
#[test]
fn an_op_dropped_by_another_runtime_is_cancelled_on_its_own() {
    let mut sim = Builder::new().seed(9).build().unwrap();
    sim.block_on(async {
        idle_processes(MANY);
        process::spawn("owner", || async {
            stash_a_pending_receive().await;
            compio::time::sleep(Duration::from_secs(3600)).await;
        });
        // Two steps, so that a pass looks at the owner after its last poll
        // and finds it with nothing to do.
        compio::time::sleep(Duration::from_millis(5)).await;
        compio::time::sleep(Duration::from_millis(5)).await;
        let dropped = STASH.with(|s| s.borrow_mut().take());
        assert!(dropped.is_some(), "the owner stashed its receive");
        drop(dropped);
        compio::time::sleep(Duration::from_millis(5)).await;
    })
    .unwrap();
}

/// A timer one runtime set is dropped by the future given to `block_on`:
/// the first deadline the run loop knew for that runtime is gone, and the
/// next timeout comes from the timers left.
#[test]
fn a_timer_dropped_by_another_runtime_no_longer_counts() {
    let log: Rc<RefCell<Vec<(&'static str, Duration)>>> = Rc::default();
    let mut sim = Builder::new().seed(10).build().unwrap();
    let l = log.clone();
    sim.block_on(async move {
        idle_processes(MANY);
        process::spawn("owner", || async {
            let mut timer: std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> =
                Box::pin(compio::time::sleep(Duration::from_secs(1)));
            std::future::poll_fn(|cx| {
                assert!(timer.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            STASH.with(|s| *s.borrow_mut() = Some(timer));
            compio::time::sleep(Duration::from_secs(3600)).await;
        });
        let late = l.clone();
        process::spawn("late", move || {
            let log = late.clone();
            async move {
                compio::time::sleep(Duration::from_millis(1500)).await;
                log.borrow_mut().push(("late", time::elapsed()));
            }
        });
        compio::time::sleep(Duration::from_millis(5)).await;
        compio::time::sleep(Duration::from_millis(5)).await;
        drop(
            STASH
                .with(|s| s.borrow_mut().take())
                .expect("the owner stashed its timer"),
        );
        compio::time::sleep(Duration::from_secs(2)).await;
        l.borrow_mut().push(("root", time::elapsed()));
    })
    .unwrap();
    assert_eq!(
        *log.borrow(),
        [
            ("late", Duration::from_millis(1500)),
            ("root", Duration::from_millis(2010)),
        ]
    );
}
