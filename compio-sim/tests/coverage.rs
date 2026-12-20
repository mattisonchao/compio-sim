//! `sometimes!`, `always!` and the coverage of a sweep.

use compio_sim::runner::{AsyncTest, Config};
use compio_sim::{always, sometimes};

#[test]
fn a_sweep_adds_up_sometimes() {
    // Each seed draws one value; some seeds draw zero.
    Config::default()
        .seeds(0..32)
        .check_coverage(true)
        .run_test(
            "a_sweep_adds_up_sometimes",
            &AsyncTest(|| async {
                let n = compio_sim::rand::below(4);
                sometimes!(n == 0, "drew zero");
                always!(n < 4, "below four");
            }),
        );
}

#[test]
#[should_panic(expected = "never made these `sometimes!` true: [\"impossible\"]")]
fn a_sweep_fails_when_sometimes_is_never_true() {
    Config::default().seeds(0..4).check_coverage(true).run(
        "a_sweep_fails_when_sometimes_is_never_true",
        || async {
            sometimes!(false, "impossible");
        },
    );
}

#[test]
#[should_panic(expected = "`always!` assertion \"positive\" failed")]
fn always_fails_the_run() {
    Config::default()
        .seeds(0..1)
        .run("always_fails_the_run", || async {
            always!(compio_sim::rand::below(1) > 0, "positive");
        });
}

#[test]
fn the_report_counts_one_run() {
    let mut sim = compio_sim::Builder::new().build().unwrap();
    sim.block_on(async {
        for i in 0..3 {
            sometimes!(i == 1, "one");
        }
        let report = compio_sim::coverage::current().unwrap();
        let one = report.sites()["one"];
        assert_eq!((one.reached, one.hit), (3, 1));
    })
    .unwrap();
    // Outside a simulation they record nothing.
    sometimes!(true, "outside");
    assert!(compio_sim::coverage::current().is_none());
}
