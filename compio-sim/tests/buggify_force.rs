//! Named `buggify!` failpoints, forced on, off or with a value, with
//! `--cfg compio_sim`.
#![cfg(compio_sim)]

use std::cell::RefCell;
use std::io;
use std::rc::Rc;
use std::time::Duration;

use compio_sim::buggify;
use compio_sim::buggify::Force;
use compio_sim::runner::{Config, Test};
use compio_sim::workload::{Phase, SpecTest, TestSpec, Workload, WorkloadCx, WorkloadResult};
use compio_sim::{Builder, Error, Event, Sim, coverage};

fn sim(seed: u64) -> Sim {
    Builder::new().seed(seed).build().unwrap()
}

/// How often each of two sites of the failpoint `shared` fired, of 100 times.
fn shared_name_fires() -> (usize, usize) {
    let (mut a, mut b) = (0, 0);
    for _ in 0..100 {
        a += usize::from(buggify!(name = "shared", p = 1.0));
        b += usize::from(buggify!(name = "shared", p = 1.0));
    }
    (a, b)
}

#[test]
fn sites_that_share_a_name_are_enabled_together() {
    let mut enabled = 0;
    for seed in 0..64 {
        let mut sim = sim(seed);
        let (a, b) = sim.block_on(async { shared_name_fires() }).unwrap();
        assert_eq!(a, b, "seed {seed}");
        assert!(a == 0 || a == 100, "seed {seed}: fired {a} of 100");
        enabled += usize::from(a == 100);
        // One enablement draw for the name, not one per site.
        let sites = sim
            .trace()
            .events()
            .iter()
            .filter(|e| matches!(e, Event::BuggifySite { .. }))
            .count();
        assert_eq!(sites, 1, "seed {seed}");
    }
    assert!((4..=40).contains(&enabled), "{enabled} of 64 enabled");
}

#[test]
fn the_trace_shows_the_name() {
    let mut sim = sim(0);
    sim.block_on(async {
        buggify!(name = "wal-read-next");
    })
    .unwrap();
    let event = sim.trace().events()[0];
    assert!(
        matches!(
            event,
            Event::BuggifySite {
                name: Some("wal-read-next"),
                ..
            }
        ),
        "{event:?}"
    );
    assert!(
        event
            .to_string()
            .starts_with("buggify site \"wal-read-next\" ("),
        "{event}"
    );
}

#[test]
fn a_forced_name_fires_every_time_in_every_seed() {
    for seed in 0..32 {
        let mut sim = sim(seed);
        let fired = sim
            .block_on(async {
                buggify::force("always");
                (0..50)
                    .filter(|_| buggify!(name = "always", p = 0.0))
                    .count()
            })
            .unwrap();
        assert_eq!(fired, 50, "seed {seed}");
        sim.check_forced().unwrap();
    }
}

#[test]
fn force_with_fires_with_its_probability() {
    let mut sim = sim(3);
    let fired = sim
        .block_on(async {
            buggify::force_with("half", 0.5);
            (0..1000).filter(|_| buggify!(name = "half")).count()
        })
        .unwrap();
    assert!((400..=600).contains(&fired), "fired {fired} of 1000");
}

#[test]
fn a_disabled_name_never_fires() {
    for seed in 0..32 {
        let mut sim = Builder::new()
            .seed(seed)
            .buggify_disable("never")
            .build()
            .unwrap();
        let fired = sim
            .block_on(async { (0..50).any(|_| buggify!(name = "never", p = 1.0)) })
            .unwrap();
        assert!(!fired, "seed {seed}");
        sim.check_forced().unwrap();
    }
}

#[test]
fn the_latest_force_of_a_name_wins() {
    let mut sim = sim(0);
    let fired = sim
        .block_on(async {
            buggify::force("flip");
            let before = buggify!(name = "flip");
            buggify::disable("flip");
            (before, buggify!(name = "flip"))
        })
        .unwrap();
    assert_eq!(fired, (true, false));
}

#[test]
fn forces_are_recorded_in_the_trace() {
    let mut sim = Builder::new()
        .buggify_force("a")
        .buggify_allow_unreached(true)
        .build()
        .unwrap();
    sim.block_on(async {
        buggify::force_with("b", 0.5);
        buggify::disable("c");
        buggify::force_value("d", 7u32);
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
        [
            ("a", Force::Fire { p: 1.0 }),
            ("b", Force::Fire { p: 0.5 }),
            ("c", Force::Disable),
            ("d", Force::Value),
        ]
    );
    assert_eq!(
        sim.trace().events()[0].to_string(),
        "buggify failpoint \"a\" forced to fire with probability 1"
    );
}

#[test]
fn a_forced_value_reaches_the_site() {
    fn read_next() -> io::Result<()> {
        if buggify!(name = "wal-read-next", p = 0.01) {
            let kind = buggify::value("wal-read-next").unwrap_or(io::ErrorKind::Other);
            return Err(kind.into());
        }
        Ok(())
    }

    let mut sim = Builder::new()
        .buggify_force("wal-read-next")
        .buggify_force_value("wal-read-next", io::ErrorKind::UnexpectedEof)
        .build()
        .unwrap();
    let delay = sim
        .block_on(async {
            assert_eq!(
                read_next().unwrap_err().kind(),
                io::ErrorKind::UnexpectedEof
            );
            buggify::force_value("advertise-delay", Duration::from_millis(250));
            buggify::value::<Duration>("advertise-delay")
        })
        .unwrap();
    assert_eq!(delay, Some(Duration::from_millis(250)));
    sim.check_forced().unwrap();
}

#[test]
fn a_value_not_forced_is_none() {
    let mut sim = sim(0);
    let value = sim
        .block_on(async { buggify::value::<u32>("nothing") })
        .unwrap();
    assert_eq!(value, None);
}

#[test]
#[should_panic(expected = "the value forced for \"typed\" is not a u64")]
fn a_value_of_another_type_panics() {
    let mut sim = sim(0);
    sim.block_on(async {
        buggify::force_value("typed", 1u32);
        buggify::value::<u64>("typed")
    })
    .unwrap();
}

#[test]
fn forces_end_with_the_simulation() {
    let mut first = sim(0);
    first
        .block_on(async {
            buggify::force("scoped");
            buggify::force_value("scoped", 1u8);
            assert!(buggify!(name = "scoped"));
        })
        .unwrap();
    let mut second = sim(0);
    let value = second
        .block_on(async { buggify::value::<u8>("scoped") })
        .unwrap();
    assert_eq!(value, None);
    second.check_forced().unwrap();
}

#[test]
fn a_forced_name_never_reached_fails_the_check() {
    let mut sim = Builder::new().buggify_force("missed-b").build().unwrap();
    sim.block_on(async {
        buggify::force_value("missed-a", ());
        buggify::force("reached");
        buggify!(name = "reached");
    })
    .unwrap();
    let err = sim.check_forced().unwrap_err();
    assert_eq!(
        err,
        Error::ForcedUnreached {
            names: vec!["missed-a".to_owned(), "missed-b".to_owned()]
        }
    );
    assert!(
        err.to_string()
            .starts_with("forced site \"missed-a\", \"missed-b\" never reached"),
        "{err}"
    );
}

#[test]
fn reading_a_forced_value_reaches_the_name() {
    let mut sim = sim(0);
    sim.block_on(async {
        buggify::force_value("read", 1u8);
        let _ = buggify::value::<u8>("read");
    })
    .unwrap();
    sim.check_forced().unwrap();
}

#[test]
fn unreached_forces_can_be_allowed() {
    let mut sim = sim(0);
    sim.block_on(async {
        buggify::force("unused");
        buggify::allow_unreached();
    })
    .unwrap();
    sim.check_forced().unwrap();

    let mut sim = Builder::new()
        .buggify_disable("unused")
        .buggify_allow_unreached(true)
        .build()
        .unwrap();
    sim.block_on(async {}).unwrap();
    sim.check_forced().unwrap();
}

#[test]
#[should_panic(expected = "forced site \"wal-read-next\" never reached")]
fn the_runner_fails_a_seed_whose_forced_name_is_never_reached() {
    Config::default().seeds(0..1).run("unreached", || async {
        buggify::force("wal-read-next");
    });
}

/// Records, per phase, whether the forced failpoint fired.
struct Forced(Rc<RefCell<Vec<(Phase, bool)>>>);

impl Forced {
    fn probe(&self, cx: &WorkloadCx) {
        self.0
            .borrow_mut()
            .push((cx.phase(), buggify!(name = "forced")));
    }
}

impl Workload for Forced {
    fn name(&self) -> String {
        "Forced".into()
    }

    async fn setup(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        self.probe(cx);
        Ok(())
    }

    async fn start(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        self.probe(cx);
        Ok(())
    }

    async fn check(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        self.probe(cx);
        Ok(())
    }
}

#[test]
fn a_forced_name_fires_in_every_phase_of_a_spec() {
    for seed in 0..8 {
        let log = Rc::new(RefCell::new(Vec::new()));
        let spec_log = log.clone();
        let test = SpecTest(move || {
            TestSpec::new()
                .workload(Forced(spec_log.clone()))
                .duration(Duration::from_secs(1))
                .buggify(0.0)
                .configure(|builder| {
                    builder.buggify_force("forced");
                })
        });
        let mut builder = Builder::new();
        builder.seed(seed);
        test.configure(&mut builder);
        let mut sim = builder.build().unwrap();
        test.run(&mut sim).unwrap();
        sim.check_forced().unwrap();
        let fired: Vec<bool> = log.borrow().iter().map(|(_, fired)| *fired).collect();
        assert_eq!(fired, [true, true, true], "seed {seed}");
    }
}

#[test]
fn coverage_counts_each_failpoint_by_name() {
    let mut sim = sim(0);
    let report = sim
        .block_on(async {
            buggify::force_with("counted", 0.5);
            for _ in 0..100 {
                buggify!(name = "counted");
            }
            buggify!();
            coverage::current().unwrap()
        })
        .unwrap();
    let counted = report.buggify()["counted"];
    assert_eq!(counted.reached, 100);
    assert!((20..=80).contains(&counted.hit), "{counted:?}");
    assert_eq!((counted.runs, counted.runs_hit), (1, 1));
    let unnamed: Vec<&String> = report
        .buggify()
        .keys()
        .filter(|k| k.as_str() != "counted")
        .collect();
    assert_eq!(unnamed.len(), 1);
    assert!(unnamed[0].contains("buggify_force.rs:"), "{unnamed:?}");
    assert!(
        report.to_string().contains("buggify   \"counted\": fired "),
        "{report}"
    );
}
