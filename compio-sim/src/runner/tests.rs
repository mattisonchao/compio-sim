use std::collections::HashMap;
use std::env;
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
#[allow(
    clippy::disallowed_types,
    reason = "the runner runs each seed on a thread of its own"
)]
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use super::config::{CFG_NOTE, Determinism};
use super::report::json_string;
use super::*;

fn lookup(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let vars: HashMap<String, String> = vars
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    move |name| vars.get(name).cloned()
}

/// A test that deadlocks with every seed, recording the seeds it ran.
#[derive(Default)]
struct Deadlocks {
    #[allow(
        clippy::disallowed_types,
        reason = "the runner runs each seed on a thread of its own"
    )]
    seeds: Mutex<Vec<u64>>,
}

impl Test for Deadlocks {
    fn run(&self, sim: &mut Sim) -> Result<(), Error> {
        self.seeds.lock().expect("not poisoned").push(sim.seed());
        sim.block_on(std::future::pending::<()>())
    }
}

/// Runs `config` on a test that fails every seed, and returns the seeds it
/// ran and the message of the panic that ended the sweep.
fn failing_run(config: &Config) -> (Vec<u64>, String) {
    let test = Deadlocks::default();
    #[allow(clippy::disallowed_methods, reason = "checks the failure message")]
    let payload = catch_unwind(AssertUnwindSafe(|| config.run_test("fails", &test)))
        .expect_err("every seed fails");
    let seeds = test.seeds;
    let message = payload
        .downcast_ref::<String>()
        .cloned()
        .expect("the runner panics with a String");
    (seeds.into_inner().expect("not poisoned"), message)
}

#[test]
fn a_prefix_names_the_variables() {
    let config = Config::from_lookup(
        "MYAPP_SIM",
        lookup(&[
            ("MYAPP_SIM_SEEDS", "10"),
            ("MYAPP_SIM_FIRST_SEED", "5"),
            ("MYAPP_SIM_CHECK_DETERMINISM", "1"),
            ("MYAPP_SIM_COVERAGE", "true"),
            ("COMPIO_SIM_SEEDS", "99"),
        ]),
    );
    assert_eq!(config.seeds, 5..15);
    assert!(config.check_determinism && config.check_coverage);
    assert_eq!(config.env_prefix, "MYAPP_SIM");
}

#[test]
fn the_default_prefix_matches_from_env_defaults() {
    let config = Config::from_lookup(DEFAULT_ENV_PREFIX, lookup(&[("MYAPP_SIM_SEED", "7")]));
    assert_eq!(config, Config::default());
    let config = Config::from_lookup(
        DEFAULT_ENV_PREFIX,
        lookup(&[
            (SEED_ENV, "3"),
            (SEEDS_ENV, "50"),
            (CHECK_DETERMINISM_ENV, "0"),
        ]),
    );
    assert_eq!(config, Config::default().seeds(3..4));
}

#[test]
fn a_prefixed_seed_runs_alone_and_replays_with_the_prefix() {
    let config = Config::from_lookup("MYAPP_SIM", lookup(&[("MYAPP_SIM_SEED", "7")]));
    let (seeds, message) = failing_run(&config);
    assert_eq!(seeds, [7]);
    assert!(
        message.ends_with(&format!(
            "\nreplay with MYAPP_SIM_SEED=7 cargo test fails{CFG_NOTE}"
        )),
        "unexpected message: {message}"
    );
}

#[test]
fn the_default_hint_names_compio_sim() {
    let (seeds, message) = failing_run(&Config::default().seeds(2..4).jobs(1));
    assert_eq!(seeds, [2]);
    assert!(
        message.ends_with(&format!(
            "\nreplay with COMPIO_SIM_SEED=2 cargo test fails{CFG_NOTE}"
        )),
        "unexpected message: {message}"
    );
}

#[test]
fn a_custom_hint_replaces_the_line() {
    let config = Config::from_lookup("MYAPP_SIM", lookup(&[("MYAPP_SIM_SEED", "7")]))
        .replay_hint(|seed, test| format!("run: just sim-replay {seed} {test}"));
    let (_, message) = failing_run(&config);
    assert!(
        message.ends_with("\nrun: just sim-replay 7 fails"),
        "unexpected message: {message}"
    );
    assert!(
        !message.contains("cargo test"),
        "unexpected message: {message}"
    );
    assert!(
        !message.contains("RUSTFLAGS"),
        "unexpected message: {message}"
    );
}

/// A build with `--cfg compio_sim` says to keep the cfg, since the printed
/// command alone would rebuild without it and run no simulated test (#254).
#[cfg(compio_sim)]
#[test]
fn the_replay_line_says_to_keep_the_cfg() {
    let (_, message) = failing_run(&Config::default().seeds(2..3));
    assert!(
        message.ends_with(
            "\nreplay with COMPIO_SIM_SEED=2 cargo test fails\n(built with --cfg compio_sim: keep the \
             same RUSTFLAGS, or the replay runs no simulated test)"
        ),
        "unexpected message: {message}"
    );
}

#[test]
fn the_determinism_hint_turns_the_check_on() {
    let config = Config::from_lookup("MYAPP_SIM", lookup(&[]));
    assert_eq!(
        config.replay_line(4, "t", Determinism::Failed),
        format!(
            "replay with MYAPP_SIM_SEED=4 MYAPP_SIM_CHECK_DETERMINISM=1 cargo test t{CFG_NOTE}"
        )
    );
}

#[test]
#[should_panic(expected = "MYAPP_SIM_SEEDS=\"many\" is not a number")]
fn a_bad_number_names_the_prefixed_variable() {
    let _ = Config::from_lookup("MYAPP_SIM", lookup(&[("MYAPP_SIM_SEEDS", "many")]));
}

/// A test that passes below `fails_from` and deadlocks from it on,
/// recording the seeds it ran.
struct FailsFrom {
    fails_from: u64,
    #[allow(
        clippy::disallowed_types,
        reason = "the runner runs each seed on a thread of its own"
    )]
    seeds: Mutex<Vec<u64>>,
}

impl FailsFrom {
    fn new(fails_from: u64) -> Self {
        Self {
            fails_from,
            seeds: Vec::new().into(),
        }
    }

    fn seeds(&self) -> Vec<u64> {
        let mut seeds = self.seeds.lock().expect("not poisoned").clone();
        seeds.sort_unstable();
        seeds
    }
}

impl Test for FailsFrom {
    fn run(&self, sim: &mut Sim) -> Result<(), Error> {
        self.seeds.lock().expect("not poisoned").push(sim.seed());
        if sim.seed() >= self.fails_from {
            sim.block_on(std::future::pending::<()>())
        } else {
            sim.block_on(async {})
        }
    }
}

#[test]
fn parallel_seeds_each_run_once() {
    let test = FailsFrom::new(u64::MAX);
    Config::default()
        .seeds(3..40)
        .jobs(4)
        .check_determinism(true)
        .run_test("passes", &test);
    let twice: Vec<u64> = (3..40).flat_map(|seed| [seed, seed]).collect();
    assert_eq!(test.seeds(), twice);
}

#[test]
fn parallel_seeds_report_the_lowest_failure() {
    let test = FailsFrom::new(9);
    #[allow(clippy::disallowed_methods, reason = "checks the failure message")]
    let payload = catch_unwind(AssertUnwindSafe(|| {
        Config::default()
            .seeds(0..64)
            .jobs(8)
            .run_test("fails", &test);
    }))
    .expect_err("seeds from 9 fail");
    let message = payload
        .downcast_ref::<String>()
        .cloned()
        .expect("the runner panics with a String");
    assert!(
        message.contains("with seed 9:"),
        "unexpected message: {message}"
    );
    let seeds = test.seeds();
    // Every seed below the failure ran.
    assert_eq!(seeds[..9], (0..9).collect::<Vec<u64>>()[..]);
}

#[test]
fn jobs_come_from_the_environment() {
    let config = Config::from_lookup("MYAPP_SIM", lookup(&[("MYAPP_SIM_JOBS", "3")]));
    assert_eq!(config.jobs, 3);
    let cpus = thread::available_parallelism().map_or(1, NonZeroUsize::get);
    let config = Config::from_lookup("MYAPP_SIM", lookup(&[("MYAPP_SIM_JOBS", "0")]));
    assert_eq!(config.jobs, cpus);
    assert_eq!(Config::default().jobs(0).jobs, cpus);
    // One seed at a time unless asked.
    let config = Config::from_lookup("MYAPP_SIM", lookup(&[]));
    assert_eq!(config.jobs, 1);
    assert_eq!(Config::default().jobs, 1);
}

#[test]
fn the_seeds_read_back_from_each_form() {
    let config = Config::from_lookup("MYAPP_SIM", lookup(&[("MYAPP_SIM_SEED", "7")]));
    assert_eq!(config.seeds, 7..8);
    let config = Config::from_lookup(
        "MYAPP_SIM",
        lookup(&[("MYAPP_SIM_SEEDS", "10"), ("MYAPP_SIM_FIRST_SEED", "5")]),
    );
    assert_eq!(config.seeds, 5..15);
    let config = Config::from_lookup("MYAPP_SIM", lookup(&[("MYAPP_SIM_FIRST_SEED", "5")]));
    assert_eq!(config.seeds, 5..9);
    let config = Config::from_lookup("MYAPP_SIM", lookup(&[]));
    assert_eq!(config.seeds, 0..4);
    assert!(!config.check_determinism);
    assert_eq!(config.check_determinism_seeds, None);
    assert_eq!(Config::default().seeds(2..6).seeds, 2..6);
    assert!(Config::default().check_determinism(true).check_determinism);
}

#[test]
fn a_sample_of_seeds_checks_determinism() {
    let config = Config::from_lookup(
        "MYAPP_SIM",
        lookup(&[
            ("MYAPP_SIM_SEEDS", "8"),
            ("MYAPP_SIM_CHECK_DETERMINISM", "1"),
            ("MYAPP_SIM_CHECK_DETERMINISM_SEEDS", "1"),
        ]),
    );
    assert_eq!(config.check_determinism_seeds, Some(1));
    let test = FailsFrom::new(u64::MAX);
    config.run_test("passes", &test);
    assert_eq!(test.seeds(), [0, 0, 1, 2, 3, 4, 5, 6, 7]);

    // In parallel too, counted from the first seed of the range.
    let test = FailsFrom::new(u64::MAX);
    Config::default()
        .seeds(10..20)
        .jobs(4)
        .check_determinism(true)
        .check_determinism_seeds(3)
        .run_test("passes", &test);
    let expected: Vec<u64> = [10, 10, 11, 11, 12, 12].into_iter().chain(13..20).collect();
    assert_eq!(test.seeds(), expected);
}

#[test]
fn the_sample_is_ignored_without_the_check() {
    let test = FailsFrom::new(u64::MAX);
    Config::default()
        .seeds(0..4)
        .check_determinism_seeds(2)
        .run_test("passes", &test);
    assert_eq!(test.seeds(), [0, 1, 2, 3]);
}

/// A test whose second and later runs draw one more random number than
/// its first, so every seed's two runs differ.
#[derive(Default)]
struct DrawsMoreEachRun {
    runs: AtomicUsize,
}

impl Test for DrawsMoreEachRun {
    fn run(&self, sim: &mut Sim) -> Result<(), Error> {
        let extra = self.runs.fetch_add(1, Ordering::AcqRel) > 0;
        sim.block_on(async move {
            if extra {
                let _ = crate::rand::u64();
            }
        })
    }
}

#[test]
fn a_checked_seed_still_catches_a_divergence() {
    let test = DrawsMoreEachRun::default();
    #[allow(clippy::disallowed_methods, reason = "checks the failure message")]
    let payload = catch_unwind(AssertUnwindSafe(|| {
        Config::default()
            .seeds(0..8)
            .check_determinism(true)
            .check_determinism_seeds(1)
            .run_test("diverges", &test);
    }))
    .expect_err("seed 0's runs differ");
    let message = payload
        .downcast_ref::<String>()
        .cloned()
        .expect("the runner panics with a String");
    assert!(
        message.contains("is not deterministic with seed 0"),
        "unexpected message: {message}"
    );
}

#[test]
fn a_single_seed_is_always_checked() {
    let config = Config::from_lookup(
        "MYAPP_SIM",
        lookup(&[
            ("MYAPP_SIM_SEED", "5"),
            ("MYAPP_SIM_CHECK_DETERMINISM", "1"),
            ("MYAPP_SIM_CHECK_DETERMINISM_SEEDS", "0"),
        ]),
    );
    let test = FailsFrom::new(u64::MAX);
    config.run_test("passes", &test);
    assert_eq!(test.seeds(), [5, 5]);
    // A sample of none checks no seed of a longer range.
    let test = FailsFrom::new(u64::MAX);
    config.seeds(5..7).run_test("passes", &test);
    assert_eq!(test.seeds(), [5, 6]);
}

#[test]
fn run_once_returns_the_value_under_the_first_seed() {
    let owned = String::from("moved in");
    let (seed, text) = Config::default()
        .seeds(9..12)
        .run_once("once", move || async move { (crate::seed(), owned) });
    assert_eq!(seed, Some(9));
    assert_eq!(text, "moved in");
    let config = Config::from_lookup("MYAPP_SIM", lookup(&[("MYAPP_SIM_SEED", "21")]));
    assert_eq!(
        config.run_once("once", || async { crate::seed() }),
        Some(21)
    );
}

#[test]
fn run_once_runs_the_body_once() {
    let runs = AtomicUsize::new(0);
    let counter = &runs;
    Config::default()
        .check_determinism(true)
        .run_once("once", move || async move {
            counter.fetch_add(1, Ordering::AcqRel)
        });
    assert_eq!(runs.load(Ordering::Acquire), 1);
}

#[test]
fn run_once_prints_the_replay_hint_on_failure() {
    let config = Config::from_lookup("MYAPP_SIM", lookup(&[("MYAPP_SIM_FIRST_SEED", "4")]));
    #[allow(clippy::disallowed_methods, reason = "checks the failure message")]
    let payload = catch_unwind(AssertUnwindSafe(|| {
        config.run_once("stuck", std::future::pending::<()>);
    }))
    .expect_err("the body deadlocks");
    let message = payload
        .downcast_ref::<String>()
        .cloned()
        .expect("the runner panics with a String");
    assert!(
        message.contains("`stuck` failed with seed 4: ")
            && message.ends_with(&format!(
                "\nreplay with MYAPP_SIM_SEED=4 cargo test stuck{CFG_NOTE}"
            )),
        "unexpected message: {message}"
    );
}

/// A test that sleeps two seconds of virtual time, with a time limit of
/// its own if `limit` holds one.
struct Naps {
    limit: Option<Option<Duration>>,
}

impl Test for Naps {
    fn configure(&self, builder: &mut Builder) {
        if let Some(limit) = self.limit {
            builder.time_limit(limit);
        }
    }

    fn run(&self, sim: &mut Sim) -> Result<(), Error> {
        sim.block_on(async { compio::time::sleep(Duration::from_secs(2)).await })
    }
}

/// A configuration whose default time limit is one second.
fn one_second_limit() -> Config {
    Config::default().seeds(0..2).configure(|builder| {
        builder.time_limit(Duration::from_secs(1));
    })
}

#[test]
fn builder_defaults_apply_to_every_test() {
    let config = one_second_limit();
    #[allow(clippy::disallowed_methods, reason = "checks the failure message")]
    let payload = catch_unwind(AssertUnwindSafe(|| {
        config.run_test("naps", &Naps { limit: None });
    }))
    .expect_err("the default time limit stops the nap");
    let message = payload
        .downcast_ref::<String>()
        .cloned()
        .expect("the runner panics with a String");
    assert!(
        message.contains("`naps` failed with seed 0: "),
        "unexpected message: {message}"
    );
    #[allow(clippy::disallowed_methods, reason = "checks the failure")]
    let once = catch_unwind(AssertUnwindSafe(|| {
        config.run_once("nap", || compio::time::sleep(Duration::from_secs(2)));
    }));
    assert!(once.is_err(), "run_once takes the defaults too");
    // Without the defaults the nap passes.
    Config::default().run_test("naps", &Naps { limit: None });
}

#[test]
fn a_tests_own_configure_wins_over_the_defaults() {
    one_second_limit().run_test("naps", &Naps { limit: Some(None) });
}

#[test]
fn builder_defaults_keep_the_seed() {
    let test = FailsFrom::new(u64::MAX);
    Config::default()
        .seeds(3..5)
        .configure(|builder| {
            builder.seed(99);
        })
        .run_test("passes", &test);
    assert_eq!(test.seeds(), [3, 4]);
}

/// A body that flips a coin under `sometimes!` and checks it with
/// `always!`.
async fn flips_a_coin() {
    let heads = crate::rand::below(2) == 0;
    crate::sometimes!(heads, "heads");
    crate::always!(heads || !heads, "a coin lands");
}

#[test]
fn a_sweep_returns_its_seeds_and_coverage() {
    let sweep = Config::default().seeds(3..11).run("flips", flips_a_coin);
    assert_eq!(sweep.seeds, 3..11);
    let heads = sweep.report.sites()["heads"];
    assert!(!heads.always);
    assert_eq!((heads.reached, heads.runs), (8, 8));
    assert_eq!(heads.hit, heads.runs_hit);
    let lands = sweep.report.sites()["a coin lands"];
    assert!(lands.always);
    assert_eq!((lands.reached, lands.hit), (8, 8));
}

#[test]
fn the_report_dir_comes_from_the_environment() {
    let config = Config::from_lookup("MYAPP_SIM", lookup(&[("MYAPP_SIM_REPORT", "out/sim")]));
    assert_eq!(config.report_dir, Some(PathBuf::from("out/sim")));
    let config = Config::from_lookup("MYAPP_SIM", lookup(&[("MYAPP_SIM_REPORT", "")]));
    assert_eq!(config.report_dir, None);
}

#[test]
fn a_report_dir_gets_one_line_per_sweep() {
    let dir = env::temp_dir().join(format!("compio-sim-report-{}", std::process::id()));
    let config = Config::default().seeds(0..4).report_dir(dir.clone());
    let sweep = config.run("reported_flips", flips_a_coin);
    config.run("reported_nothing", || async {});
    let binary = env::current_exe()
        .expect("the test binary has a path")
        .file_stem()
        .expect("the test binary has a name")
        .to_string_lossy()
        .into_owned();
    let text = std::fs::read_to_string(dir.join(format!("{binary}.jsonl")))
        .expect("the report was written");
    std::fs::remove_dir_all(&dir).expect("the report dir is removed");
    let heads = sweep.report.sites()["heads"];
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines,
        [
            format!(
                "{{\"test\":\"reported_flips\",\"seeds\":{{\"start\":0,\"end\":4}},\
                 \"assertions\":{{\"a coin lands\":{{\"kind\":\"always\",\"reached\":4,\
                 \"true\":4,\"runs\":4,\"runs_true\":4}},\"heads\":{{\"kind\":\"sometimes\",\
                 \"reached\":4,\"true\":{},\"runs\":4,\"runs_true\":{}}}}},\"buggify\":{{}}}}",
                heads.hit, heads.runs_hit
            ),
            "{\"test\":\"reported_nothing\",\"seeds\":{\"start\":0,\"end\":4},\
             \"assertions\":{},\"buggify\":{}}"
                .to_owned(),
        ]
    );
}

#[test]
fn json_strings_are_escaped() {
    assert_eq!(
        json_string("a \"b\"\\c\nd\u{1}é"),
        "\"a \\\"b\\\"\\\\c\\nd\\u0001é\""
    );
}

#[test]
fn a_seed_of_u64_max_runs_that_seed() {
    let config = Config::from_lookup(
        DEFAULT_ENV_PREFIX,
        lookup(&[(SEED_ENV, "18446744073709551615")]),
    );
    let (seeds, _) = failing_run(&config);
    assert_eq!(seeds, [u64::MAX]);
}

#[test]
fn a_sweep_of_zero_seeds_fails() {
    let config = Config::from_lookup(DEFAULT_ENV_PREFIX, lookup(&[(SEEDS_ENV, "0")]));
    // A sweep that runs nothing must not pass as if every seed did.
    let (seeds, _) = failing_run(&config);
    assert_eq!(seeds, []);
}

#[test]
fn an_empty_seed_variable_counts_as_unset() {
    #[allow(
        clippy::disallowed_methods,
        reason = "checks that reading does not panic"
    )]
    let config =
        catch_unwind(|| Config::from_lookup(DEFAULT_ENV_PREFIX, lookup(&[(SEED_ENV, "")])))
            .expect("an empty COMPIO_SIM_SEED is read as unset");
    assert_eq!(config, Config::default());
}

/// The message the runner panics with for `name`, through [`Config::run`]
/// (whose unchecked seeds keep bounded traces) or [`Config::run_test`]
/// (which keeps full ones).
fn failure<F, Fut>(config: &Config, bounded: bool, body: F) -> String
where
    F: Fn() -> Fut + Sync,
    Fut: std::future::Future,
    Fut::Output: TestResult,
{
    #[allow(clippy::disallowed_methods, reason = "checks the failure message")]
    let payload = catch_unwind(AssertUnwindSafe(|| {
        if bounded {
            config.run("fails", body);
        } else {
            config.run_test("fails", &AsyncTest(body));
        }
    }))
    .expect_err("the seed fails");
    payload
        .downcast_ref::<String>()
        .cloned()
        .expect("the runner panics with a String")
}

#[test]
fn an_unchecked_failure_reads_the_same_with_bounded_traces() {
    let config = Config::default().seeds(5..6).check_determinism(false);
    let errs = |bounded| {
        failure(&config, bounded, || async {
            compio::time::sleep(Duration::from_millis(3)).await;
            let _ = crate::rand::below(10);
            Err::<(), _>("boom")
        })
    };
    assert_eq!(errs(true), errs(false));
    let stuck = |bounded| failure(&config, bounded, std::future::pending::<()>);
    assert_eq!(stuck(true), stuck(false));
}

// Counts the runs of `diverges` to make its runs differ.
static DIVERGING_RUNS: AtomicUsize = AtomicUsize::new(0);

#[test]
fn a_checked_seed_reports_its_divergence_in_full_through_run() {
    // As `sim-replay` runs a seed: with the determinism check.
    let config = Config::default().seeds(7..8).check_determinism(true);
    let diverges = || async {
        // Every second run draws once more than the one before it.
        if DIVERGING_RUNS.fetch_add(1, Ordering::SeqCst) % 2 == 1 {
            let _ = crate::rand::below(10);
        }
        compio::time::sleep(Duration::from_millis(1)).await;
    };
    DIVERGING_RUNS.store(0, Ordering::SeqCst);
    let bounded = failure(&config, true, diverges);
    DIVERGING_RUNS.store(0, Ordering::SeqCst);
    let full = failure(&config, false, diverges);
    assert!(bounded.contains("is not deterministic"), "{bounded}");
    assert_eq!(bounded, full);
}
