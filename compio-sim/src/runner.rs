//! Runs a test body under the simulation once per seed.

mod config;
mod report;
mod slot;
mod sweep;

use std::fmt::Debug;
use std::future::Future;

use crate::{Builder, Error, Sim};

pub use self::config::Config;
pub use self::report::Sweep;

/// Replays exactly this seed.
pub const SEED_ENV: &str = "COMPIO_SIM_SEED";
/// How many seeds to run.
pub const SEEDS_ENV: &str = "COMPIO_SIM_SEEDS";
/// The first of the seeds to run.
pub const FIRST_SEED_ENV: &str = "COMPIO_SIM_FIRST_SEED";
/// Set to `1` to run every seed twice and compare the traces.
pub const CHECK_DETERMINISM_ENV: &str = "COMPIO_SIM_CHECK_DETERMINISM";
/// With the determinism check on, how many seeds, from the first, it covers;
/// see [`Config::check_determinism_seeds`].
pub const CHECK_DETERMINISM_SEEDS_ENV: &str = "COMPIO_SIM_CHECK_DETERMINISM_SEEDS";
/// Set to `1` to print the coverage of `sometimes!`, `always!` and `buggify!`
/// after the seeds, and to fail if a `sometimes!` was reached but never true.
pub const COVERAGE_ENV: &str = "COMPIO_SIM_COVERAGE";
/// How many seeds of a test may run at once; see [`Config::jobs`].
pub const JOBS_ENV: &str = "COMPIO_SIM_JOBS";
/// A directory where each sweep that passes appends a JSON line with its
/// seeds and coverage; see [`Config::report_dir`].
pub const REPORT_ENV: &str = "COMPIO_SIM_REPORT";
/// Set to `1` to run the first seed once, discarded, before the sweep; see
/// [`Config::warm_up`].
pub const WARM_UP_ENV: &str = "COMPIO_SIM_WARM_UP";

/// The prefix of the variables [`Config::from_env`] reads.
pub const DEFAULT_ENV_PREFIX: &str = "COMPIO_SIM";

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
    Config::from_env().run_bounded(name, &crate::workload::SpecTest(spec));
}

#[cfg(test)]
mod tests;
