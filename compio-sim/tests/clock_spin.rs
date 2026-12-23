//! Code that busy-waits on the clock inside one poll, with
//! `--cfg compio_sim`: past a threshold each clock read moves virtual time
//! a little, so the wait ends, and past a limit the run fails.
#![cfg(all(compio_sim, target_os = "linux"))]
#![allow(
    clippy::disallowed_methods,
    reason = "busy-waits on the real clock functions inside a simulation"
)]

use std::hint::black_box;
use std::time::{Duration, Instant};

use compio_sim::time::{self, ClockSpin};
use compio_sim::{Builder, Error, LivelockCause, process, runner};

/// Reads the clock until it passes `start + wait`, never yielding.
fn spin_for(wait: Duration) {
    let start = Instant::now();
    while Instant::now() < start + wait {}
}

#[test]
fn a_spin_until_a_moment_passes_ends() {
    runner::run("a_spin_until_a_moment_passes_ends", || async {
        let before = time::elapsed();
        spin_for(Duration::from_micros(1));
        let spun = time::elapsed() - before;
        assert!(spun >= Duration::from_micros(1), "{spun:?}");
        // 100 ns per read past the threshold: a few reads more.
        assert!(spun < Duration::from_micros(2), "{spun:?}");
    });
}

#[test]
fn a_spin_in_a_process_ends_too() {
    runner::run("a_spin_in_a_process_ends_too", || async {
        let done = std::rc::Rc::new(std::cell::Cell::new(false));
        let flag = done.clone();
        process::spawn("spinner", move || {
            let flag = flag.clone();
            async move {
                spin_for(Duration::from_millis(1));
                flag.set(true);
            }
        });
        compio::time::sleep(Duration::from_millis(10)).await;
        assert!(done.get());
    });
}

#[test]
fn the_builder_sets_threshold_and_step() {
    let mut sim = Builder::new()
        .clock_spin(
            ClockSpin::default()
                .threshold(10)
                .step(Duration::from_micros(1)),
        )
        .build()
        .unwrap();
    let spun = sim
        .block_on(async {
            let before = time::elapsed();
            spin_for(Duration::from_micros(5));
            time::elapsed() - before
        })
        .unwrap();
    // A microsecond per read past the tenth.
    assert!(spun >= Duration::from_micros(5), "{spun:?}");
    assert!(spun <= Duration::from_micros(6), "{spun:?}");
}

/// A crate that calibrates its clock on first use spins on the monotonic
/// clock for up to 200 ms. It caches the calibration for the whole process,
/// so only the first run spins: this test checks that it finishes, not that
/// it replays.
#[test]
fn a_crate_that_calibrates_its_clock_starts() {
    let mut sim = Builder::new().build().unwrap();
    sim.block_on(async {
        let clock = quanta::Clock::new();
        black_box(clock.now());
    })
    .unwrap();
}

/// Settings that fail a spin quickly.
fn quick() -> ClockSpin {
    ClockSpin::default().threshold(1_000).limit(100_000)
}

#[test]
fn an_endless_spin_fails_the_run() {
    let mut sim = Builder::new().clock_spin(quick()).build().unwrap();
    let err = sim
        .block_on(async {
            loop {
                black_box(Instant::now());
            }
        })
        .unwrap_err();
    assert!(
        matches!(
            err,
            Error::Livelock {
                cause: LivelockCause::ClockSpin,
                steps: 100_001,
                ..
            }
        ),
        "{err:?}"
    );
    assert!(err.to_string().contains("busy-waits on the clock"), "{err}");
}

#[test]
fn an_endless_spin_in_a_process_fails_the_run() {
    let mut sim = Builder::new().clock_spin(quick()).build().unwrap();
    let err = sim
        .block_on(async {
            process::spawn("spinner", || async {
                loop {
                    black_box(Instant::now());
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

/// The order in which, with seed `seed`, a process whose blocking closure
/// spins the clock past a timer of a later process resumes, and that
/// timer's task runs.
fn spin_past_a_timer(seed: u64) -> Vec<&'static str> {
    use std::cell::RefCell;
    use std::rc::Rc;

    let order: Rc<RefCell<Vec<&'static str>>> = Rc::default();
    let mut sim = Builder::new()
        .seed(seed)
        .clock_spin(
            ClockSpin::default()
                .threshold(10)
                .step(Duration::from_millis(1))
                .limit(None),
        )
        .build()
        .unwrap();
    let log = order.clone();
    sim.block_on(async move {
        // Spawned first, so the run loop asks it before the timer's.
        let spinner = log.clone();
        process::spawn("spinner", move || {
            let log = spinner.clone();
            async move {
                compio::time::sleep(Duration::from_millis(10)).await;
                // Runs inside the poll that hands it out, and moves virtual
                // time from 10 ms to past 20 ms.
                compio::runtime::spawn_blocking(|| spin_for(Duration::from_millis(50)))
                    .await
                    .unwrap();
                log.borrow_mut().push("spinner");
            }
        });
        let sleeper = log.clone();
        process::spawn("sleeper", move || {
            let log = sleeper.clone();
            async move {
                compio::time::sleep(Duration::from_millis(20)).await;
                log.borrow_mut().push("sleeper");
            }
        });
        compio::time::sleep(Duration::from_secs(1)).await;
    })
    .unwrap();
    order.take()
}

/// A spawn_blocking closure that spins the clock runs inside the poll of
/// its runtime, so virtual time moves during the run loop's pass over the
/// runtimes. A runtime asked after it whether it needs a poll must see the
/// time as it is then: the timer that the spin made due is found in the
/// same pass, and its task becomes runnable with the spinner's, which the
/// seed then orders either way.
#[test]
fn a_timer_a_spin_makes_due_is_found_in_the_same_pass() {
    let orders: Vec<Vec<&str>> = (0..16).map(spin_past_a_timer).collect();
    for order in &orders {
        assert_eq!(order.len(), 2, "both ran: {order:?}");
    }
    assert!(
        orders.iter().any(|order| order[0] == "sleeper"),
        "the timer's task never ran first, so it never became runnable with \
         the spinner's: {orders:?}"
    );
    assert!(
        orders.iter().any(|order| order[0] == "spinner"),
        "{orders:?}"
    );
}
