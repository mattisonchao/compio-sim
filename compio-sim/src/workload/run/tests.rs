use std::time::Duration;

use super::*;
use crate::Builder;

/// The report of a stuck run after many events, with the trace bounded or
/// not.
fn report_after_many_events(bounded: bool) -> String {
    let mut builder = Builder::new();
    builder.seed(5);
    if bounded {
        builder.bounded_trace();
    }
    let mut sim = builder.build().expect("a simulation");
    sim.block_on(async {
        for _ in 0..1_000 {
            let _ = crate::rand::below(10);
            compio::time::sleep(Duration::from_millis(1)).await;
        }
        state_report()
    })
    .expect("the run ends")
}

#[test]
fn a_stuck_run_reports_the_same_last_events_with_a_bounded_trace() {
    let full = report_after_many_events(false);
    let bounded = report_after_many_events(true);
    assert!(full.contains("last events:"), "{full}");
    assert_eq!(full.lines().filter(|l| l.starts_with("  ")).count(), 20);
    assert_eq!(bounded, full);
}
