//! Without `--cfg compio_sim`, forcing a `buggify!` failpoint has no effect
//! and is never checked.
#![cfg(not(compio_sim))]
// Without the cfg, `buggify!` is the constant `false`: that is the point.
#![allow(clippy::assertions_on_constants)]

use compio_sim::{Builder, buggify};

#[test]
fn forces_do_nothing_without_the_cfg() {
    let mut sim = Builder::new()
        .buggify_force("wal-read-next")
        .buggify_force_value("wal-read-next", 3u8)
        .build()
        .unwrap();
    let seen = sim
        .block_on(async {
            buggify::force("kv-iter");
            buggify::disable("kv-iter-close");
            buggify::force_value("kv-iter", 1u8);
            (
                buggify!(name = "wal-read-next"),
                buggify::value::<u8>("kv-iter"),
            )
        })
        .unwrap();
    assert_eq!(seen, (false, None));
    sim.check_forced().unwrap();
}

#[test]
#[should_panic(expected = "must be called inside a simulation")]
fn forcing_outside_a_simulation_panics() {
    buggify::force("outside");
}
