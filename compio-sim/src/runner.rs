//! Runs a test body under the simulation once per seed.

use std::fmt::Debug;
use std::future::Future;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::{env, thread};

use crate::{Builder, Error, Sim, Trace, coverage};

/// Replays exactly this seed.
pub const SEED_ENV: &str = "COMPIO_SIM_SEED";
/// How many seeds to run.
pub const SEEDS_ENV: &str = "COMPIO_SIM_SEEDS";
/// The first of the seeds to run.
pub const FIRST_SEED_ENV: &str = "COMPIO_SIM_FIRST_SEED";
/// Set to `1` to run every seed twice and compare the traces.
pub const CHECK_DETERMINISM_ENV: &str = "COMPIO_SIM_CHECK_DETERMINISM";
/// Set to `1` to print the coverage of `sometimes!`, `always!` and `buggify!`
/// after the seeds, and to fail if a `sometimes!` was reached but never true.
pub const COVERAGE_ENV: &str = "COMPIO_SIM_COVERAGE";

/// Seeds run by default.
const DEFAULT_SEEDS: u64 = 4;

/// The value a simulated test body may return.
pub trait TestResult {
    /// Panics if the value reports a failure.
    fn check(self);
}

impl TestResult for () {
    fn check(self) {}
}

impl<E: Debug> TestResult for Result<(), E> {
    fn check(self) {
        if let Err(e) = self {
            panic!("test returned an error: {e:?}");
        }
    }
}

/// Runs `body` with the [`Config`] taken from the environment. This is what
/// `#[compio_sim::test]` expands to.
///
/// # Panics
///
/// See [`Config::run`] and [`Config::from_env`].
pub fn run<F, Fut>(name: &str, body: F)
where
    F: Fn() -> Fut + Sync,
    Fut: Future,
    Fut::Output: TestResult,
{
    Config::from_env().run(name, body);
}

/// Which seeds a test runs and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    seeds: Range<u64>,
    check_determinism: bool,
    check_coverage: bool,
}

impl Default for Config {
    /// Seeds 0 to 3, without the determinism check.
    fn default() -> Self {
        Self {
            seeds: 0..DEFAULT_SEEDS,
            check_determinism: false,
            check_coverage: false,
        }
    }
}

impl Config {
    /// Reads the configuration from the environment:
    ///
    /// - `COMPIO_SIM_SEED=<n>` runs seed `n` alone.
    /// - Otherwise `COMPIO_SIM_SEEDS` seeds run (default 4), starting at
    ///   `COMPIO_SIM_FIRST_SEED` (default 0).
    /// - `COMPIO_SIM_CHECK_DETERMINISM=1` runs each seed twice and compares.
    /// - `COMPIO_SIM_COVERAGE=1` checks the coverage of the sweep; see
    ///   [`Config::check_coverage`].
    ///
    /// # Panics
    ///
    /// Panics if a seed variable is set but is not a number.
    #[must_use]
    pub fn from_env() -> Self {
        let seeds = match env_u64(SEED_ENV) {
            Some(seed) => seed..seed.saturating_add(1),
            None => {
                let first = env_u64(FIRST_SEED_ENV).unwrap_or(0);
                let count = env_u64(SEEDS_ENV).unwrap_or(DEFAULT_SEEDS);
                first..first.saturating_add(count)
            }
        };
        Self {
            seeds,
            check_determinism: env_flag(CHECK_DETERMINISM_ENV),
            check_coverage: env_flag(COVERAGE_ENV),
        }
    }

    /// Sets the seeds to run.
    #[must_use]
    pub fn seeds(mut self, seeds: Range<u64>) -> Self {
        self.seeds = seeds;
        self
    }

    /// Sets whether each seed runs twice, failing at the first event where the
    /// two [`Trace`]s differ.
    #[must_use]
    pub fn check_determinism(mut self, check: bool) -> Self {
        self.check_determinism = check;
        self
    }

    /// Sets whether the sweep checks its coverage: after the last seed it
    /// prints how often each `sometimes!` and `always!` was reached and true
    /// (and each `buggify!` failpoint reached and fired), and fails if a
    /// `sometimes!` was reached but never true.
    #[must_use]
    pub fn check_coverage(mut self, check: bool) -> Self {
        self.check_coverage = check;
        self
    }

    /// Runs the async `body` under a fresh simulation for each seed.
    ///
    /// # Panics
    ///
    /// See [`Config::run_test`].
    pub fn run<F, Fut>(&self, name: &str, body: F)
    where
        F: Fn() -> Fut + Sync,
        Fut: Future,
        Fut::Output: TestResult,
    {
        self.run_test(name, &AsyncTest(body));
    }

    /// Runs `test` under a fresh simulation for each seed.
    ///
    /// # Panics
    ///
    /// Panics if a seed fails, deadlocks or (when checking) does not replay,
    /// or (when checking coverage) if a `sometimes!` was never true.
    /// A panic of the test is printed by the panic hook as usual, followed by
    /// the seed and how to replay it, and is then resumed.
    pub fn run_test<T: Test + Sync + ?Sized>(&self, name: &str, test: &T) {
        let mut sweep = coverage::Report::default();
        for seed in self.seeds.clone() {
            let (first, first_datagrams, report) = run_seed(name, seed, test);
            sweep.merge(&report);
            if self.check_determinism {
                let (second, second_datagrams, _) = run_seed(name, seed, test);
                if let Some(divergence) = first.first_divergence(&second) {
                    panic!(
                        "compio-sim: `{name}` is not deterministic with seed {seed}, \
                         {divergence}\nreplay with {SEED_ENV}={seed} \
                         {CHECK_DETERMINISM_ENV}=1 cargo test {name}"
                    );
                }
                if first_datagrams != second_datagrams {
                    panic!(
                        "compio-sim: `{name}` is not deterministic with seed {seed}: the two \
                         runs sent different UDP payloads\nreplay with {SEED_ENV}={seed} \
                         {CHECK_DETERMINISM_ENV}=1 cargo test {name}"
                    );
                }
            }
        }
        if self.check_coverage && !sweep.is_empty() {
            eprintln!(
                "compio-sim: coverage of `{name}` over {} seeds:\n{sweep}",
                self.seeds.end - self.seeds.start
            );
            let never = sweep.never_hit();
            assert!(
                never.is_empty(),
                "compio-sim: `{name}` never made these `sometimes!` true: {never:?}"
            );
        }
    }
}

/// One simulated test, run once per seed by [`Config::run_test`].
///
/// [`AsyncTest`] runs a single async body; other kinds of test can drive the
/// simulation in several phases.
pub trait Test {
    /// Adjusts the simulation before it is built. The seed is already set.
    fn configure(&self, builder: &mut Builder) {
        let _ = builder;
    }

    /// Runs the test once in `sim`, panicking if it fails.
    ///
    /// # Errors
    ///
    /// Returns the [`Error`] of a simulation that could not finish.
    fn run(&self, sim: &mut Sim) -> Result<(), Error>;
}

/// A [`Test`] made of one async body, which may return `()` or
/// `Result<(), E>`.
#[derive(Debug, Clone, Copy)]
pub struct AsyncTest<F>(pub F);

impl<F, Fut> Test for AsyncTest<F>
where
    F: Fn() -> Fut,
    Fut: Future,
    Fut::Output: TestResult,
{
    fn run(&self, sim: &mut Sim) -> Result<(), Error> {
        sim.block_on(async { (self.0)().await.check() })
    }
}

/// Runs one seed on a thread of its own.
///
/// Some state is made once per thread from the OS's random source: the
/// keys of `std`'s hash maps and `rand`'s thread generator. On a new thread
/// it is made inside the simulation, from the seed, so two runs of a seed
/// iterate their hash maps in the same order.
fn run_seed<T: Test + Sync + ?Sized>(
    name: &str,
    seed: u64,
    test: &T,
) -> (Trace, u64, coverage::Report) {
    let current = thread::current();
    let mut builder = thread::Builder::new();
    if let Some(thread_name) = current.name() {
        builder = builder.name(thread_name.to_owned());
    }
    thread::scope(|scope| {
        let run = builder
            .spawn_scoped(scope, || run_seed_here(name, seed, test))
            .expect("compio-sim: failed to start a thread for the seed");
        match run.join() {
            Ok(run) => run,
            Err(payload) => resume_unwind(payload),
        }
    })
}

/// Runs one seed on this thread. Returns its trace, the digest of the UDP
/// payloads it sent (zero without `--cfg compio_sim`) and its coverage.
fn run_seed_here<T: Test + ?Sized>(
    name: &str,
    seed: u64,
    test: &T,
) -> (Trace, u64, coverage::Report) {
    let replay = || format!("replay with {SEED_ENV}={seed} cargo test {name}");
    // Catch the panic to report the seed that failed, then re-raise it.
    #[allow(clippy::disallowed_methods, reason = "reports the failing seed")]
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        let mut builder = Builder::new();
        builder.seed(seed);
        test.configure(&mut builder);
        builder.seed(seed);
        let mut sim = builder
            .build()
            .expect("compio-sim: failed to build the runtime");
        let result = test.run(&mut sim).and_then(|()| sim.check_forced());
        #[cfg(compio_sim)]
        let datagrams = sim.datagram_digest();
        #[cfg(not(compio_sim))]
        let datagrams = 0;
        let report = if result.is_ok() {
            sim.enter(coverage::take)
        } else {
            coverage::Report::default()
        };
        (result, (sim.trace(), datagrams, report))
    }));
    match outcome {
        Ok((Ok(()), run)) => run,
        Ok((Err(e), _)) => panic!(
            "compio-sim: `{name}` failed with seed {seed}: {e}\n{}",
            replay()
        ),
        Err(payload) => {
            eprintln!("compio-sim: `{name}` failed with seed {seed}\n{}", replay());
            resume_unwind(payload)
        }
    }
}

fn env_u64(name: &str) -> Option<u64> {
    let value = env::var(name).ok()?;
    match value.trim().parse() {
        Ok(n) => Some(n),
        Err(_) => panic!("compio-sim: {name}={value:?} is not a number"),
    }
}

fn env_flag(name: &str) -> bool {
    env::var(name).is_ok_and(|v| !matches!(v.trim(), "" | "0" | "false"))
}

/// Runs the [`TestSpec`](crate::workload::TestSpec) that `spec` makes, once
/// per seed, with the [`Config`] taken from the environment. This is what
/// `#[compio_sim::test]` on a `fn() -> TestSpec` expands to.
///
/// # Panics
///
/// See [`Config::run_test`] and [`Config::from_env`].
pub fn run_spec<F>(name: &str, spec: F)
where
    F: Fn() -> crate::workload::TestSpec + Sync,
{
    Config::from_env().run_test(name, &crate::workload::SpecTest(spec));
}
