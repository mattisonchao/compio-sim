//! Test specs with `--cfg compio_sim`: BUGGIFY only in the start phase,
//! and only in some seeds.
#![cfg(all(compio_sim, target_os = "linux"))]

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use compio_sim::buggify;
use compio_sim::runner::Test;
use compio_sim::workload::{Phase, SpecTest, TestSpec, Workload, WorkloadCx, WorkloadResult};

/// Counts, per phase, how often a site that always fires when enabled fired.
struct Fires(Rc<RefCell<Vec<(Phase, bool)>>>);

impl Fires {
    fn probe(&self, cx: &WorkloadCx) {
        let mut fired = false;
        for _ in 0..100 {
            fired |= buggify!(1.0);
        }
        self.0.borrow_mut().push((cx.phase(), fired));
    }
}

impl Workload for Fires {
    fn name(&self) -> String {
        "Fires".into()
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
fn buggify_fires_only_in_the_start_phase_of_some_seeds() {
    let mut start_fired = 0;
    for seed in 0..64 {
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut sim = compio_sim::Builder::new().seed(seed).build().unwrap();
        let spec_log = log.clone();
        SpecTest(move || {
            TestSpec::new()
                .workload(Fires(spec_log.clone()))
                .duration(Duration::from_secs(1))
        })
        .run(&mut sim)
        .unwrap();
        let log = log.borrow();
        assert_eq!(log.len(), 3);
        assert!(
            !log[0].1 && !log[2].1,
            "buggify fired outside start: {log:?}"
        );
        start_fired += usize::from(log[1].1);
    }
    assert!(start_fired > 0, "buggify never fired");
    // The site is enabled in about a quarter of the seeds, and BUGGIFY is
    // on in about half.
    assert!(
        start_fired < 32,
        "buggify fired in {start_fired} seeds of 64"
    );
}

#[test]
fn buggify_stays_off_when_the_spec_turns_it_off() {
    for seed in 0..16 {
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut sim = compio_sim::Builder::new().seed(seed).build().unwrap();
        let spec_log = log.clone();
        SpecTest(move || {
            TestSpec::new()
                .workload(Fires(spec_log.clone()))
                .buggify(0.0)
        })
        .run(&mut sim)
        .unwrap();
        assert!(log.borrow().iter().all(|(_, fired)| !fired));
    }
}

#[test]
fn the_drawn_buggify_switch_decides_the_start_phase() {
    for seed in 0..32 {
        let log = Rc::new(RefCell::new(Vec::new()));
        let drawn = Rc::new(RefCell::new(None));
        let mut sim = compio_sim::Builder::new().seed(seed).build().unwrap();
        let (spec_log, spec_drawn) = (log.clone(), drawn.clone());
        struct Peek(Rc<RefCell<Option<bool>>>);
        impl Workload for Peek {
            fn name(&self) -> String {
                "Peek".into()
            }
            async fn start(&mut self, cx: &WorkloadCx) -> WorkloadResult {
                *self.0.borrow_mut() = Some(cx.drawn().buggify);
                Ok(())
            }
        }
        SpecTest(move || {
            TestSpec::new()
                .workload(Fires(spec_log.clone()))
                .workload(Peek(spec_drawn.clone()))
        })
        .run(&mut sim)
        .unwrap();
        if !drawn.borrow().unwrap() {
            assert!(!log.borrow()[1].1);
        }
    }
}
