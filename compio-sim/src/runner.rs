//! Runs a test body under the simulation once per seed.

use std::fmt::{self, Debug};
use std::future::Future;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::Arc;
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

/// Makes the line that tells how to replay a failed seed, from the seed and
/// the test's name.
type ReplayHint = Arc<dyn Fn(u64, &str) -> String + Send + Sync>;

/// Which seeds a test runs and how.
#[derive(Clone)]
pub struct Config {
    seeds: Range<u64>,
    check_determinism: bool,
    check_coverage: bool,
    env_prefix: String,
    replay_hint: Option<ReplayHint>,
}

impl Default for Config {
    /// Seeds 0 to 3, without the determinism check, with replay hints that
    /// name the `COMPIO_SIM_` variables.
    fn default() -> Self {
        Self {
            seeds: 0..DEFAULT_SEEDS,
            check_determinism: false,
            check_coverage: false,
            env_prefix: DEFAULT_ENV_PREFIX.to_owned(),
            replay_hint: None,
        }
    }
}

impl Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("seeds", &self.seeds)
            .field("check_determinism", &self.check_determinism)
            .field("check_coverage", &self.check_coverage)
            .field("env_prefix", &self.env_prefix)
            .field("replay_hint", &self.replay_hint.as_ref().map(|_| "custom"))
            .finish()
    }
}

impl PartialEq for Config {
    /// Two configurations are equal when they run the same seeds the same
    /// way. Two custom replay hints are equal only if they are the same
    /// closure.
    fn eq(&self, other: &Self) -> bool {
        let same_hint = match (&self.replay_hint, &other.replay_hint) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        self.seeds == other.seeds
            && self.check_determinism == other.check_determinism
            && self.check_coverage == other.check_coverage
            && self.env_prefix == other.env_prefix
            && same_hint
    }
}

impl Eq for Config {}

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
        Self::from_env_with_prefix(DEFAULT_ENV_PREFIX)
    }

    /// Reads the configuration from variables named after `prefix`, for a
    /// project that names its own. With the prefix `MYAPP_SIM` it reads
    /// `MYAPP_SIM_SEED`, `MYAPP_SIM_SEEDS`, `MYAPP_SIM_FIRST_SEED`,
    /// `MYAPP_SIM_CHECK_DETERMINISM` and `MYAPP_SIM_COVERAGE`, with the meanings
    /// [`Config::from_env`] gives the `COMPIO_SIM_` ones, and a failed seed
    /// prints `replay with MYAPP_SIM_SEED=<seed> cargo test <name>`.
    ///
    /// [`Config::from_env`] is `from_env_with_prefix("COMPIO_SIM")`.
    ///
    /// # Panics
    ///
    /// Panics if a seed variable is set but is not a number.
    #[must_use]
    pub fn from_env_with_prefix(prefix: &str) -> Self {
        Self::from_lookup(prefix, |name| env::var(name).ok())
    }

    /// Reads the configuration from variables named after `prefix`, taking
    /// their values from `lookup`.
    fn from_lookup(prefix: &str, lookup: impl Fn(&str) -> Option<String>) -> Self {
        let number = |suffix: &str| {
            let name = env_name(prefix, suffix);
            lookup(&name).map(|value| parse_u64(&name, &value))
        };
        let flag = |suffix: &str| lookup(&env_name(prefix, suffix)).is_some_and(|v| is_set(&v));
        let seeds = match number("SEED") {
            Some(seed) => seed..seed.saturating_add(1),
            None => {
                let first = number("FIRST_SEED").unwrap_or(0);
                let count = number("SEEDS").unwrap_or(DEFAULT_SEEDS);
                first..first.saturating_add(count)
            }
        };
        Self {
            seeds,
            check_determinism: flag("CHECK_DETERMINISM"),
            check_coverage: flag("COVERAGE"),
            env_prefix: prefix.to_owned(),
            replay_hint: None,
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

    /// Replaces the line printed after a failed seed, which by default reads
    /// `replay with <PREFIX>_SEED=<seed> cargo test <name>`. `hint` gets the
    /// seed and the test's name and returns the whole line. Use it when a
    /// project replays some other way, such as a `just` recipe.
    ///
    /// The line also replaces the default one when a seed fails the
    /// determinism check, so the command it gives should check determinism
    /// too.
    #[must_use]
    pub fn replay_hint<F>(mut self, hint: F) -> Self
    where
        F: Fn(u64, &str) -> String + Send + Sync + 'static,
    {
        self.replay_hint = Some(Arc::new(hint));
        self
    }

    /// The line that tells how to replay `seed` of the test `name`, naming
    /// the determinism check if `determinism` says it failed.
    fn replay_line(&self, seed: u64, name: &str, determinism: Determinism) -> String {
        if let Some(hint) = &self.replay_hint {
            return hint(seed, name);
        }
        let seed_var = env_name(&self.env_prefix, "SEED");
        match determinism {
            Determinism::Unchecked => format!("replay with {seed_var}={seed} cargo test {name}"),
            Determinism::Failed => {
                let check_var = env_name(&self.env_prefix, "CHECK_DETERMINISM");
                format!("replay with {seed_var}={seed} {check_var}=1 cargo test {name}")
            }
        }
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
            let replay = self.replay_line(seed, name, Determinism::Unchecked);
            let (first, first_datagrams, report) = run_seed(name, seed, test, &replay);
            sweep.merge(&report);
            if self.check_determinism {
                let (second, second_datagrams, _) = run_seed(name, seed, test, &replay);
                let replay = self.replay_line(seed, name, Determinism::Failed);
                if let Some(divergence) = first.first_divergence(&second) {
                    panic!(
                        "compio-sim: `{name}` is not deterministic with seed {seed}, \
                         {divergence}\n{replay}"
                    );
                }
                if first_datagrams != second_datagrams {
                    panic!(
                        "compio-sim: `{name}` is not deterministic with seed {seed}: the two \
                         runs sent different UDP payloads\n{replay}"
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
    replay: &str,
) -> (Trace, u64, coverage::Report) {
    let current = thread::current();
    let mut builder = thread::Builder::new();
    if let Some(thread_name) = current.name() {
        builder = builder.name(thread_name.to_owned());
    }
    thread::scope(|scope| {
        let run = builder
            .spawn_scoped(scope, || run_seed_here(name, seed, test, replay))
            .expect("compio-sim: failed to start a thread for the seed");
        match run.join() {
            Ok(run) => run,
            Err(payload) => resume_unwind(payload),
        }
    })
}

/// Runs one seed on this thread. Returns its trace, the digest of the UDP
/// payloads it sent (zero without `--cfg compio_sim`) and its coverage.
/// A failure prints `replay`, the line that tells how to replay the seed.
fn run_seed_here<T: Test + ?Sized>(
    name: &str,
    seed: u64,
    test: &T,
    replay: &str,
) -> (Trace, u64, coverage::Report) {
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
        Ok((Err(e), _)) => panic!("compio-sim: `{name}` failed with seed {seed}: {e}\n{replay}"),
        Err(payload) => {
            eprintln!("compio-sim: `{name}` failed with seed {seed}\n{replay}");
            resume_unwind(payload)
        }
    }
}

/// Whether a failed seed's replay line should turn the determinism check on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Determinism {
    /// The seed failed on its own.
    Unchecked,
    /// Two runs of the seed differed.
    Failed,
}

/// The name of the variable `<prefix>_<suffix>`.
fn env_name(prefix: &str, suffix: &str) -> String {
    format!("{prefix}_{suffix}")
}

fn parse_u64(name: &str, value: &str) -> u64 {
    match value.trim().parse() {
        Ok(n) => n,
        Err(_) => panic!("compio-sim: {name}={value:?} is not a number"),
    }
}

/// Whether a flag's value turns it on.
fn is_set(value: &str) -> bool {
    !matches!(value.trim(), "" | "0" | "false")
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    #[allow(
        clippy::disallowed_types,
        reason = "the runner runs each seed on a thread of its own"
    )]
    use std::sync::Mutex;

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
            message.ends_with("\nreplay with MYAPP_SIM_SEED=7 cargo test fails"),
            "unexpected message: {message}"
        );
    }

    #[test]
    fn the_default_hint_names_compio_sim() {
        let (seeds, message) = failing_run(&Config::default().seeds(2..4));
        assert_eq!(seeds, [2]);
        assert!(
            message.ends_with("\nreplay with COMPIO_SIM_SEED=2 cargo test fails"),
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
    }

    #[test]
    fn the_determinism_hint_turns_the_check_on() {
        let config = Config::from_lookup("MYAPP_SIM", lookup(&[]));
        assert_eq!(
            config.replay_line(4, "t", Determinism::Failed),
            "replay with MYAPP_SIM_SEED=4 MYAPP_SIM_CHECK_DETERMINISM=1 cargo test t"
        );
    }

    #[test]
    #[should_panic(expected = "MYAPP_SIM_SEEDS=\"many\" is not a number")]
    fn a_bad_number_names_the_prefixed_variable() {
        let _ = Config::from_lookup("MYAPP_SIM", lookup(&[("MYAPP_SIM_SEEDS", "many")]));
    }
}
