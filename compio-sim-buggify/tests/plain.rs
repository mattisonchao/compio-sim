//! Without a simulation: `buggify!` never fires and `process_local!` is a
//! plain static.
#![allow(
    clippy::disallowed_methods,
    reason = "checks that a process-local value is shared by real threads"
)]
// Without the cfg, `buggify!` is the constant `false`: that is the point.
#![allow(clippy::assertions_on_constants)]

use std::sync::atomic::{AtomicU64, Ordering};

use compio_sim_buggify::{buggify, process_local};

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
