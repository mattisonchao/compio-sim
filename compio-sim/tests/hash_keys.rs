//! Hash-map keys a thread made before its simulation was built, and the
//! fresh-thread helper that avoids them.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::collections::HashMap;
use std::hash::RandomState;
use std::time::Duration;

use compio_sim::{Builder, Error, Event, Trace};

/// Sleeps once per key of a hash map, in the map's iteration order, so the
/// trace's time jumps follow that order.
async fn sleep_in_map_order() {
    let map: HashMap<u64, ()> = (1..=16).map(|key| (key, ())).collect();
    for key in map.keys() {
        compio::time::sleep(Duration::from_millis(*key)).await;
    }
}

/// The time jumps of a run of seed 7 built on this thread.
fn run_here(check: bool) -> Result<Trace, Error> {
    let mut sim = Builder::new()
        .seed(7)
        .check_determinism(check)
        .build()
        .unwrap();
    sim.block_on(sleep_in_map_order())?;
    Ok(sim.trace())
}

fn advances(trace: &Trace) -> Vec<Duration> {
    trace
        .events()
        .iter()
        .filter_map(|event| match event {
            Event::Advance { to } => Some(*to),
            _ => None,
        })
        .collect()
}

#[test]
fn keys_made_before_the_simulation_fail_the_check() {
    let _ = RandomState::new();
    let error = run_here(true).expect_err("the thread's hash keys predate the simulation");
    assert!(
        matches!(error, Error::StaleHashKeys),
        "unexpected error: {error}"
    );
    let message = error.to_string();
    assert!(
        message.contains("RandomState") && message.contains("on_fresh_thread"),
        "the message names the cause and the fix: {message}"
    );
}

#[test]
fn keys_made_before_the_simulation_only_warn_without_the_check() {
    let _ = RandomState::new();
    let first = run_here(false).expect("a warning does not fail the run");
    let second = run_here(false).expect("a warning does not fail the run");
    // The keys moved on between the two runs, so the maps iterate
    // differently: what the warning is about.
    assert_ne!(advances(&first), advances(&second));
}

#[test]
fn a_fresh_thread_per_run_replays() {
    let _ = RandomState::new();
    let first = compio_sim::on_fresh_thread(|| run_here(true)).expect("fresh keys");
    let second = compio_sim::on_fresh_thread(|| run_here(true)).expect("fresh keys");
    assert_eq!(first.first_divergence(&second), None);
    assert_eq!(advances(&first), advances(&second));
}

#[test]
fn the_fresh_thread_helper_returns_and_resumes_panics() {
    let borrowed = String::from("borrowed");
    let length = compio_sim::on_fresh_thread(|| borrowed.len());
    assert_eq!(length, 8);
    #[allow(
        clippy::disallowed_methods,
        reason = "checks that the panic comes back"
    )]
    let payload = std::panic::catch_unwind(|| {
        compio_sim::on_fresh_thread(|| panic!("inside the fresh thread"));
    })
    .expect_err("the panic is resumed");
    assert_eq!(
        payload.downcast_ref::<&str>(),
        Some(&"inside the fresh thread")
    );
}

#[test]
fn the_runner_checks_determinism_on_fresh_threads() {
    let _ = RandomState::new();
    compio_sim::runner::Config::default()
        .seeds(0..4)
        .check_determinism(true)
        .run("hash_keys_runner", sleep_in_map_order);
}

/// Case B of #37: keys an earlier simulation on the thread made from its
/// seed only warn, even under the check.
#[test]
fn keys_from_an_earlier_simulation_pass_the_check() {
    compio_sim::on_fresh_thread(|| {
        run_here(true).expect("the first simulation makes the keys");
        run_here(true).expect("keys from an earlier simulation only warn");
        run_here(true).expect("keys from an earlier simulation only warn");
    });
}

/// The simulations on one thread replay together: the same sequence on
/// another fresh thread gives the same traces, in order.
#[test]
fn the_simulations_on_a_thread_replay_together() {
    let sequence = || {
        compio_sim::on_fresh_thread(|| {
            let first = run_here(true).unwrap();
            let second = run_here(true).unwrap();
            (advances(&first), advances(&second))
        })
    };
    let (a_first, a_second) = sequence();
    let (b_first, b_second) = sequence();
    assert_eq!(a_first, b_first);
    assert_eq!(a_second, b_second);
}

/// Case A of #37 stays case A: keys the thread took from the OS fail the
/// check in every simulation after them, not only the first.
#[test]
fn keys_from_the_os_fail_every_checked_simulation() {
    compio_sim::on_fresh_thread(|| {
        let _ = RandomState::new();
        for _ in 0..2 {
            let error = run_here(true).expect_err("OS keys predate the simulation");
            assert!(matches!(error, Error::StaleHashKeys), "{error}");
        }
    });
}
