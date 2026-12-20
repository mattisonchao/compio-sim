//! `buggify!` and `process_local!` in a simulation, with `--cfg compio_sim`.
#![cfg(compio_sim)]
#![allow(
    clippy::disallowed_types,
    reason = "a static collects what every process incarnation saw"
)]

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use compio::time::sleep;
use compio_sim::{Builder, Event, buggify, process, process_local};

fn hits(seed: u64) -> Vec<bool> {
    let mut sim = Builder::new().seed(seed).build().unwrap();
    sim.block_on(async { (0..200).map(|_| buggify!()).collect() })
        .unwrap()
}

#[test]
fn buggify_replays_from_the_seed() {
    for seed in 0..32 {
        assert_eq!(hits(seed), hits(seed));
    }
}

#[test]
fn some_sites_are_enabled_and_fire_sometimes() {
    let runs: Vec<Vec<bool>> = (0..200).map(hits).collect();
    let enabled = runs.iter().filter(|r| r.iter().any(|&f| f)).count();
    // About a quarter of the seeds enable the site.
    assert!((20..=90).contains(&enabled), "{enabled} of 200 enabled");
    for run in runs.iter().filter(|r| r.iter().any(|&f| f)) {
        let fired = run.iter().filter(|&&f| f).count();
        // An enabled site fires about a quarter of the time.
        assert!((20..=90).contains(&fired), "fired {fired} of 200 times");
    }
}

#[test]
fn an_enabled_site_with_probability_one_always_fires() {
    for seed in 0..64 {
        let mut sim = Builder::new().seed(seed).build().unwrap();
        let fired: Vec<bool> = sim
            .block_on(async { (0..20).map(|_| buggify!(1.0)).collect() })
            .unwrap();
        assert!(fired.iter().all(|&f| f) || fired.iter().all(|&f| !f));
    }
}

#[test]
fn buggify_is_recorded_in_the_trace() {
    let mut sim = Builder::new().build().unwrap();
    sim.block_on(async {
        buggify!();
    })
    .unwrap();
    assert!(
        sim.trace()
            .events()
            .iter()
            .any(|e| matches!(e, Event::BuggifySite { file, .. } if file.ends_with("buggify.rs")))
    );
}

#[test]
fn buggify_outside_a_simulation_is_false() {
    let _sim = Builder::new().build().unwrap();
    assert!((0..1000).all(|_| !buggify!(1.0)));
}

process_local! {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    static DROPS: Dropped = Dropped;
}

static DROPPED: AtomicUsize = AtomicUsize::new(0);

struct Dropped;

impl Drop for Dropped {
    fn drop(&mut self) {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

fn bump() -> u64 {
    COUNTER.with(|c| c.fetch_add(1, Ordering::Relaxed) + 1)
}

#[test]
fn each_process_incarnation_has_its_own_value() {
    static SEEN: Mutex<Vec<(&str, u64)>> = Mutex::new(Vec::new());
    let mut sim = Builder::new().build().unwrap();
    sim.block_on(async {
        let a = process::spawn("a", || async {
            bump();
            SEEN.lock().unwrap().push(("a", bump()));
            sleep(Duration::from_secs(3600)).await;
        });
        process::spawn("b", || async {
            SEEN.lock().unwrap().push(("b", bump()));
        });
        sleep(Duration::from_secs(1)).await;
        // The root of the simulation has a value of its own.
        assert_eq!(bump(), 1);
        process::restart(a);
        sleep(Duration::from_secs(1)).await;
    })
    .unwrap();
    // `a` counted to 2 in each incarnation; `b` to 1.
    let mut seen = SEEN.lock().unwrap().clone();
    seen.sort();
    assert_eq!(seen, [("a", 2), ("a", 2), ("b", 1)]);
}

#[test]
fn a_kill_drops_the_values_of_the_process() {
    let mut sim = Builder::new().build().unwrap();
    let before = DROPPED.load(Ordering::Relaxed);
    sim.block_on(async {
        let p = process::spawn("p", || async {
            DROPS.with(|_| ());
            sleep(Duration::from_secs(3600)).await;
        });
        sleep(Duration::from_secs(1)).await;
        assert_eq!(DROPPED.load(Ordering::Relaxed), before);
        process::kill(p);
        assert_eq!(DROPPED.load(Ordering::Relaxed), before + 1);
    })
    .unwrap();
}

#[test]
fn simulations_do_not_share_values() {
    for _ in 0..2 {
        let mut sim = Builder::new().build().unwrap();
        assert_eq!(sim.block_on(async { bump() }).unwrap(), 1);
    }
}
