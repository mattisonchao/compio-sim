//! Without a simulation: `buggify!` never fires, `process_local!` is a
//! plain static and `core_local!` a plain thread-local.
#![allow(
    clippy::disallowed_methods,
    reason = "checks how process-local and core-local values meet real threads"
)]
// Without the cfg, `buggify!` is the constant `false`: that is the point.
#![allow(clippy::assertions_on_constants)]

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};

use compio_sim_buggify::{buggify, core_local, process_local};

process_local! {
    static COUNTER: AtomicU64 = AtomicU64::new(10);
}

#[test]
fn buggify_is_false() {
    for _ in 0..1000 {
        assert!(!buggify!());
        assert!(!buggify!(1.0));
    }
}

#[test]
fn process_local_is_one_value() {
    COUNTER.with(|c| c.fetch_add(1, Ordering::Relaxed));
    let seen = std::thread::spawn(|| COUNTER.with(|c| c.load(Ordering::Relaxed)))
        .join()
        .unwrap();
    assert!(seen >= 11);
}

#[test]
#[cfg(not(compio_sim))]
fn named_buggify_is_false_and_does_not_evaluate() {
    fn never() -> f64 {
        panic!("evaluated")
    }
    assert!(!buggify!(name = "plain"));
    assert!(!buggify!(name = "plain", p = never()));
    assert!(!buggify!(never()));
}

#[test]
fn value_is_none() {
    assert_eq!(compio_sim_buggify::value::<u32>("plain"), None);
}

core_local! {
    static PER_THREAD: Cell<u64> = Cell::new(10);
}

#[test]
fn core_local_is_a_thread_local() {
    PER_THREAD.with(|c| c.set(c.get() + 1));
    let seen = std::thread::spawn(|| PER_THREAD.with(Cell::get))
        .join()
        .unwrap();
    assert_eq!(seen, 10);
    assert_eq!(PER_THREAD.with(Cell::get), 11);
}
