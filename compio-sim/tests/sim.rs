//! Tests of `Sim`, `rand`, `Trace` and the runner.
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "checks real blocking work, panics and real time, and collects results across threads"
)]

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use compio::time::{sleep, timeout};
use compio_sim::{Builder, Error, Escapes, Event, LivelockCause, Sim, runner};

fn sim(seed: u64) -> Sim {
    Builder::new().seed(seed).build().unwrap()
}

#[test]
fn hours_of_sleep_take_no_real_time() {
    let real = Instant::now();
    let mut sim = Builder::new().time_limit(None).build().unwrap();
    sim.block_on(async {
        let start = compio::time::Instant::now();
        sleep(Duration::from_secs(10 * 3600)).await;
        assert_eq!(start.elapsed(), Duration::from_secs(10 * 3600));
    })
    .unwrap();
    assert_eq!(sim.elapsed(), Duration::from_secs(10 * 3600));
    assert!(real.elapsed() < Duration::from_secs(5));
}

#[test]
fn timeouts_fire_in_virtual_time() {
    let mut sim = sim(0);
    let result = sim
        .block_on(async { timeout(Duration::from_secs(5), sleep(Duration::from_secs(60))).await })
        .unwrap();
    assert!(result.is_err());
    assert_eq!(sim.elapsed(), Duration::from_secs(5));

    // The inner future wins when it is faster.
    let result = sim
        .block_on(async { timeout(Duration::from_secs(5), sleep(Duration::from_secs(1))).await })
        .unwrap();
    assert!(result.is_ok());
    assert_eq!(sim.elapsed(), Duration::from_secs(6));
}

#[test]
fn spawned_tasks_wake_in_deadline_order() {
    let mut sim = sim(0);
    let order = sim
        .block_on(async {
            let order = Rc::new(RefCell::new(Vec::new()));
            let handles: Vec<_> = [3u64, 1, 2]
                .into_iter()
                .map(|secs| {
                    let order = order.clone();
                    compio::runtime::spawn(async move {
                        sleep(Duration::from_secs(secs)).await;
                        order.borrow_mut().push((secs, compio_sim::time::elapsed()));
                    })
                })
                .collect();
            for handle in handles {
                handle.await.unwrap();
            }
            Rc::try_unwrap(order).unwrap().into_inner()
        })
        .unwrap();
    assert_eq!(
        order,
        [1, 2, 3].map(|s| (s, Duration::from_secs(s))).to_vec()
    );
}

/// Sleeps for random durations and returns the trace.
fn random_sleeps(seed: u64) -> compio_sim::Trace {
    let mut sim = sim(seed);
    sim.block_on(async {
        for _ in 0..10 {
            let ms = compio_sim::rand::below(1000);
            sleep(Duration::from_millis(ms)).await;
        }
    })
    .unwrap();
    sim.trace()
}

#[test]
fn same_seed_gives_same_trace() {
    let a = random_sleeps(7);
    let b = random_sleeps(7);
    assert_eq!(a, b);
    assert_eq!(a.digest(), b.digest());
    assert_eq!(a.first_divergence(&b), None);
    assert!(
        a.events()
            .iter()
            .any(|e| matches!(e, Event::Advance { .. }))
    );
    assert!(a.events().iter().any(|e| matches!(e, Event::Random { .. })));
}

#[test]
fn different_seeds_give_different_traces() {
    let a = random_sleeps(1);
    let b = random_sleeps(2);
    assert_ne!(a.digest(), b.digest());
    assert!(a.first_divergence(&b).is_some());
}

#[test]
fn deadlock_is_reported() {
    let mut sim = Builder::new().io_grace(Duration::ZERO).build().unwrap();
    let err = sim
        .block_on(async {
            sleep(Duration::from_secs(2)).await;
            std::future::pending::<()>().await
        })
        .unwrap_err();
    assert_eq!(
        err,
        Error::Deadlock {
            elapsed: Duration::from_secs(2)
        }
    );
    assert!(err.to_string().contains("deadlock"));
}

// With `--cfg compio_sim` no real I/O happens, so there is no grace period.
#[cfg(not(compio_sim))]
#[test]
fn deadlock_is_reported_after_the_io_grace_period() {
    let mut sim = Builder::new()
        .io_grace(Duration::from_millis(20))
        .build()
        .unwrap();
    let real = Instant::now();
    let err = sim.block_on(std::future::pending::<()>()).unwrap_err();
    assert!(matches!(err, Error::Deadlock { .. }));
    assert!(real.elapsed() >= Duration::from_millis(20));
}

#[test]
fn deadlock_on_a_task_that_never_finishes() {
    let mut sim = Builder::new().io_grace(Duration::ZERO).build().unwrap();
    let err = sim
        .block_on(async {
            let stuck = compio::runtime::spawn(std::future::pending::<()>());
            stuck.await
        })
        .unwrap_err();
    assert!(matches!(err, Error::Deadlock { .. }));
}

#[test]
fn time_limit_stops_endless_timers() {
    let mut sim = Builder::new()
        .time_limit(Duration::from_secs(60))
        .build()
        .unwrap();
    let err = sim
        .block_on(async {
            let mut ticks = compio::time::interval(Duration::from_secs(1));
            loop {
                ticks.tick().await;
            }
        })
        .unwrap_err();
    assert_eq!(
        err,
        Error::TimeLimit {
            seed: 0,
            limit: Duration::from_secs(60)
        }
    );
    assert!(sim.elapsed() <= Duration::from_secs(60));
}

#[test]
fn real_blocking_work_finishes_within_the_grace_period() {
    // Sleeping a real thread is an escape under `--cfg compio_sim`; this test
    // sleeps on purpose.
    let mut sim = Builder::new()
        .escapes(Escapes::fail().allow("nanosleep"))
        .build()
        .unwrap();
    let value = sim
        .block_on(async {
            compio::runtime::spawn_blocking(|| {
                std::thread::sleep(Duration::from_millis(5));
                42
            })
            .await
            .unwrap()
        })
        .unwrap();
    assert_eq!(value, 42);
}

#[test]
fn panic_is_resumed_and_tears_the_simulation_down() {
    let mut sim = sim(0);
    let result = catch_unwind(AssertUnwindSafe(|| {
        sim.block_on(async {
            compio::runtime::spawn(std::future::pending::<()>()).detach();
            panic!("boom")
        })
    }));
    assert!(result.is_err());
    let again = catch_unwind(AssertUnwindSafe(|| sim.block_on(async {})));
    assert!(again.is_err());
}

#[test]
fn free_functions_know_the_simulation() {
    assert!(!compio_sim::is_simulation());
    assert_eq!(compio_sim::seed(), None);
    let mut sim = sim(9);
    sim.block_on(async {
        assert!(compio_sim::is_simulation());
        assert_eq!(compio_sim::seed(), Some(9));
    })
    .unwrap();
    assert!(!compio_sim::is_simulation());
}

#[test]
fn rand_helpers_stay_in_range() {
    let mut sim = sim(3);
    sim.block_on(async {
        for _ in 0..1000 {
            assert!(compio_sim::rand::below(7) < 7);
            assert!((10..20).contains(&compio_sim::rand::range(10..20)));
            let x = compio_sim::rand::f64();
            assert!((0.0..1.0).contains(&x));
        }
        assert!(!compio_sim::rand::chance(0.0));
        assert!(compio_sim::rand::chance(1.0));
        let mut items = [1, 2, 3, 4, 5];
        compio_sim::rand::shuffle(&mut items);
        items.sort();
        assert_eq!(items, [1, 2, 3, 4, 5]);
        assert_eq!(compio_sim::rand::choose::<u8>(&[]), None);
        let mut buf = [0u8; 13];
        compio_sim::rand::fill(&mut buf);
        assert_ne!(buf, [0; 13]);
    })
    .unwrap();
}

#[test]
#[should_panic(expected = "inside a simulation")]
fn rand_outside_a_simulation_panics() {
    let _ = compio_sim::rand::u64();
}

#[test]
fn runner_runs_each_seed() {
    let seen = Mutex::new(Vec::new());
    let seen_ref = &seen;
    runner::Config::default()
        .seeds(5..8)
        .run("runner_runs_each_seed", move || async move {
            seen_ref.lock().unwrap().push(compio_sim::seed().unwrap());
        });
    // Seeds may run at once, in any order.
    let mut seen = seen.into_inner().unwrap();
    seen.sort_unstable();
    assert_eq!(seen, [5, 6, 7]);
}

#[test]
fn runner_determinism_check_passes_for_deterministic_code() {
    runner::Config::default()
        .seeds(0..3)
        .check_determinism(true)
        .run("deterministic", || async {
            for _ in 0..5 {
                sleep(Duration::from_millis(compio_sim::rand::below(100))).await;
            }
        });
}

#[test]
fn runner_determinism_check_finds_the_divergent_step() {
    // State outside the simulation leaks into the second run.
    static RUNS: AtomicU64 = AtomicU64::new(0);
    let result = catch_unwind(|| {
        runner::Config::default()
            .seeds(0..1)
            .check_determinism(true)
            .run("leaky", || async {
                let _ = compio_sim::rand::u64();
                let extra = RUNS.fetch_add(1, Ordering::Relaxed);
                sleep(Duration::from_secs(1 + extra)).await;
            });
    });
    let message = *result.unwrap_err().downcast::<String>().unwrap();
    assert!(
        message.contains("not deterministic with seed 0"),
        "{message}"
    );
    assert!(message.contains("at step 1"), "{message}");
    assert!(message.contains("COMPIO_SIM_SEED=0"), "{message}");
}

#[test]
fn runner_reports_the_failing_seed() {
    let result = catch_unwind(|| {
        runner::Config::default()
            .seeds(0..1)
            .run("deadlocks", std::future::pending::<()>);
    });
    let message = *result.unwrap_err().downcast::<String>().unwrap();
    assert!(message.contains("failed with seed 0"), "{message}");
    assert!(message.contains("deadlock"), "{message}");
}

#[test]
fn runner_runs_custom_tests() {
    struct TwoPhases;
    impl runner::Test for TwoPhases {
        fn configure(&self, builder: &mut Builder) {
            builder.io_grace(Duration::ZERO);
        }
        fn run(&self, sim: &mut Sim) -> Result<(), Error> {
            sim.block_on(async { sleep(Duration::from_secs(1)).await })?;
            sim.block_on(async {
                assert_eq!(compio_sim::time::elapsed(), Duration::from_secs(1));
            })
        }
    }
    runner::Config::default()
        .seeds(0..2)
        .check_determinism(true)
        .run_test("two_phases", &TwoPhases);
}

#[test]
fn enter_makes_futures_and_tasks_for_block_on() {
    let mut sim = sim(4);
    let (nap, task) = sim.enter(|| {
        assert_eq!(compio_sim::seed(), Some(4));
        let nap = timeout(Duration::from_secs(5), sleep(Duration::from_secs(60)));
        let task = compio::runtime::spawn(async { compio_sim::time::elapsed() });
        (nap, task)
    });
    assert!(!compio_sim::is_simulation());
    assert!(sim.block_on(nap).unwrap().is_err());
    assert_eq!(sim.elapsed(), Duration::from_secs(5));
    // The task was queued before the first `block_on`, so it ran at once.
    assert_eq!(sim.block_on(task).unwrap().unwrap(), Duration::ZERO);
}

/// A future that is always ready to run again but never finishes.
fn spin() -> impl std::future::Future<Output = ()> {
    std::future::poll_fn(|cx| {
        cx.waker().wake_by_ref();
        std::task::Poll::Pending
    })
}

#[test]
fn spinning_without_time_is_a_livelock() {
    let mut sim = Builder::new().livelock_limit(Some(10_000)).build().unwrap();
    let err = sim.block_on(spin()).unwrap_err();
    assert_eq!(
        err,
        Error::Livelock {
            steps: 10_000,
            elapsed: Duration::ZERO,
            cause: LivelockCause::Steps,
        }
    );

    // Spinning tasks are caught too, after time moved.
    let mut sim = Builder::new().livelock_limit(Some(10_000)).build().unwrap();
    let err = sim
        .block_on(async {
            compio::time::sleep(Duration::from_secs(1)).await;
            compio::runtime::spawn(spin()).detach();
            std::future::pending::<()>().await;
        })
        .unwrap_err();
    assert!(
        matches!(err, Error::Livelock { elapsed, .. } if elapsed == Duration::from_secs(1)),
        "{err:?}"
    );
}

#[test]
fn busy_work_that_lets_time_pass_is_no_livelock() {
    let mut sim = Builder::new().livelock_limit(Some(100)).build().unwrap();
    sim.block_on(async {
        for _ in 0..1000 {
            compio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .unwrap();
    // Off: a long spin is left alone.
    let mut sim = Builder::new().livelock_limit(None).build().unwrap();
    let mut polls = 0;
    sim.block_on(std::future::poll_fn(|cx| {
        polls += 1;
        if polls == 100_000 {
            return std::task::Poll::Ready(());
        }
        cx.waker().wake_by_ref();
        std::task::Poll::Pending
    }))
    .unwrap();
}

#[test]
fn the_default_time_limit_is_an_hour_and_names_the_seed() {
    let endless = async || {
        let mut ticks = compio::time::interval(Duration::from_secs(1));
        loop {
            ticks.tick().await;
        }
    };
    let mut sim = Builder::new().seed(7).build().unwrap();
    let err = sim.block_on(endless()).unwrap_err();
    let hour = Duration::from_secs(3600);
    assert_eq!(
        err,
        Error::TimeLimit {
            seed: 7,
            limit: hour
        }
    );
    assert!(sim.elapsed() <= hour);
    let message = err.to_string();
    assert!(message.contains("seed 7"), "{message}");
    assert!(message.contains(&format!("{hour:?}")), "{message}");

    // An hour exactly is within the limit.
    let mut sim = Builder::new().build().unwrap();
    sim.block_on(async { compio::time::sleep(hour).await })
        .unwrap();
}

#[test]
fn time_limit_none_lets_time_run_past_an_hour() {
    let mut sim = Builder::new().time_limit(None).build().unwrap();
    sim.block_on(async { compio::time::sleep(Duration::from_secs(24 * 3600)).await })
        .unwrap();
    assert_eq!(sim.elapsed(), Duration::from_secs(24 * 3600));
}
