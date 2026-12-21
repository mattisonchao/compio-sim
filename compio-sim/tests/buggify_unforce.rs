//! `buggify!` sites that stay off unless forced, and undoing a force, with
//! `--cfg compio_sim`.
#![cfg(compio_sim)]

use compio_sim::buggify;
use compio_sim::buggify::Force;
use compio_sim::{Builder, Error, Event, Sim, coverage};

fn sim(seed: u64) -> Sim {
    Builder::new().seed(seed).build().unwrap()
}

/// Reaches a mix of drawing sites, and with `extra` also sites that are off
/// or have `p = 0`, returning which drawing sites fired.
fn mixed_sites(extra: bool) -> Vec<bool> {
    let mut fired = Vec::new();
    for i in 0..40 {
        if extra {
            assert!(!buggify!(name = "quiet", off));
            assert!(!buggify!(name = "zero", p = 0.0));
            assert!(!buggify!(0.0));
        }
        fired.push(buggify!());
        fired.push(buggify!(name = "loud", p = 0.5));
        if extra {
            let noted = buggify!(name = "noted", off, fired = i % 3 == 0);
            assert_eq!(noted, i % 3 == 0);
        }
        fired.push(buggify!(0.75));
    }
    fired
}

#[test]
fn off_and_zero_sites_leave_every_trace_unchanged() {
    for seed in 0..64 {
        let mut without = sim(seed);
        let a = without.block_on(async { mixed_sites(false) }).unwrap();
        let mut with = sim(seed);
        let b = with.block_on(async { mixed_sites(true) }).unwrap();
        assert_eq!(a, b, "seed {seed}");
        assert_eq!(
            without.trace().digest(),
            with.trace().digest(),
            "seed {seed}"
        );
    }
}

#[test]
fn a_forced_off_site_fires_and_unforce_turns_it_off_again() {
    for seed in 0..16 {
        let mut sim = sim(seed);
        let fired = sim
            .block_on(async {
                let before = buggify!(name = "dormant", off);
                buggify::force("dormant");
                let forced = buggify!(name = "dormant", off);
                buggify::unforce("dormant");
                let after = buggify!(name = "dormant", off);
                (before, forced, after)
            })
            .unwrap();
        assert_eq!(fired, (false, true, false), "seed {seed}");
        sim.check_forced().unwrap();
    }
}

#[test]
fn unforce_restores_the_seed_s_own_choices() {
    for seed in 0..32 {
        let mut plain = sim(seed);
        let expected = plain
            .block_on(async { (0..50).map(|_| buggify!(name = "site")).collect::<Vec<_>>() })
            .unwrap();
        let mut undone = sim(seed);
        let got = undone
            .block_on(async {
                buggify::force("site");
                buggify::disable("site");
                buggify::force_value("site", 3u8);
                buggify::unforce("site");
                assert_eq!(buggify::value::<u8>("site"), None);
                (0..50).map(|_| buggify!(name = "site")).collect::<Vec<_>>()
            })
            .unwrap();
        assert_eq!(expected, got, "seed {seed}");
    }
}

#[test]
fn unforce_is_recorded_in_the_trace() {
    let mut sim = sim(0);
    sim.block_on(async {
        buggify::force("a");
        buggify::unforce("a");
        buggify!(name = "a", off);
    })
    .unwrap();
    let forces: Vec<(&str, Force)> = sim
        .trace()
        .events()
        .iter()
        .filter_map(|e| match e {
            Event::BuggifyForce { name, force } => Some((*name, *force)),
            _ => None,
        })
        .collect();
    assert_eq!(
        forces,
        [("a", Force::Fire { p: 1.0 }), ("a", Force::Unforced)]
    );
    assert_eq!(
        sim.trace().events()[1].to_string(),
        "buggify failpoint \"a\" unforced"
    );
}

#[test]
fn the_builder_can_undo_a_planned_force() {
    let mut sim = Builder::new()
        .buggify_force("planned")
        .buggify_force_value("planned", 1u8)
        .buggify_unforce("planned")
        .build()
        .unwrap();
    let fired = sim
        .block_on(async {
            (
                buggify!(name = "planned", off),
                buggify::value::<u8>("planned"),
            )
        })
        .unwrap();
    assert_eq!(fired, (false, None));
    // Nothing is left forced, so nothing has to be reached.
    sim.check_forced().unwrap();
    assert!(
        sim.trace().events().is_empty(),
        "{:?}",
        sim.trace().events()
    );
}

#[test]
fn a_name_forced_then_unforced_must_still_be_reached() {
    let mut sim = sim(0);
    sim.block_on(async {
        buggify::force("missed");
        buggify::unforce("missed");
    })
    .unwrap();
    assert_eq!(
        sim.check_forced().unwrap_err(),
        Error::ForcedUnreached {
            names: vec!["missed".to_owned()]
        }
    );
}

#[test]
fn coverage_counts_off_sites_and_noted_fires() {
    let mut sim = sim(0);
    let report = sim
        .block_on(async {
            for i in 0..10 {
                buggify!(name = "off-site", off);
                buggify!(name = "value-gated", off, fired = i < 4);
            }
            buggify::force("off-site");
            buggify!(name = "off-site", off);
            buggify::disable("value-gated");
            assert!(!buggify!(name = "value-gated", off, fired = true));
            coverage::current().unwrap()
        })
        .unwrap();
    let off = report.buggify()["off-site"];
    assert_eq!((off.reached, off.hit), (11, 1));
    let gated = report.buggify()["value-gated"];
    assert_eq!((gated.reached, gated.hit), (11, 4));
}
