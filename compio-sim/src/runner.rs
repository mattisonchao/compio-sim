//! Runs a test body under the simulation once per seed.

use std::any::Any;
use std::collections::BTreeMap;
use std::fmt::{self, Debug};
use std::fs::OpenOptions;
use std::future::Future;
use std::io::Write;
use std::num::NonZeroUsize;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;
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

/// Makes the line that tells how to replay a failed seed, from the seed and
/// the test's name.
type ReplayHint = Arc<dyn Fn(u64, &str) -> String + Send + Sync>;

/// Adjusts every test's [`Builder`] before the test's own
/// [`Test::configure`].
type Configure = Arc<dyn Fn(&mut Builder) + Send + Sync>;

/// Which seeds a test runs and how.
///
/// The settings that say which seeds run, and which of them are checked for
/// determinism, can be read back as fields, so code that takes the
/// configuration from the environment sees what it selected. Each is set
/// with the setter of the same name.
#[derive(Clone)]
pub struct Config {
    /// The seeds to run; see [`Config::seeds`](Config#method.seeds).
    pub seeds: Range<u64>,
    /// Whether each seed checked runs twice; see
    /// [`Config::check_determinism`](Config#method.check_determinism).
    pub check_determinism: bool,
    /// How many seeds, from the first, the determinism check covers, or
    /// `None` for all of them; see
    /// [`Config::check_determinism_seeds`](Config#method.check_determinism_seeds).
    pub check_determinism_seeds: Option<u64>,
    check_coverage: bool,
    jobs: usize,
    warm_up: bool,
    env_prefix: String,
    replay_hint: Option<ReplayHint>,
    configure: Option<Configure>,
    report_dir: Option<PathBuf>,
}

impl Default for Config {
    /// Seeds 0 to 3, without the determinism check, with replay hints that
    /// name the `COMPIO_SIM_` variables.
    fn default() -> Self {
        Self {
            seeds: 0..DEFAULT_SEEDS,
            check_determinism: false,
            check_determinism_seeds: None,
            check_coverage: false,
            jobs: DEFAULT_JOBS,
            warm_up: false,
            env_prefix: DEFAULT_ENV_PREFIX.to_owned(),
            replay_hint: None,
            configure: None,
            report_dir: None,
        }
    }
}

impl Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("seeds", &self.seeds)
            .field("check_determinism", &self.check_determinism)
            .field("check_determinism_seeds", &self.check_determinism_seeds)
            .field("check_coverage", &self.check_coverage)
            .field("jobs", &self.jobs)
            .field("warm_up", &self.warm_up)
            .field("env_prefix", &self.env_prefix)
            .field("replay_hint", &self.replay_hint.as_ref().map(|_| "custom"))
            .field("configure", &self.configure.as_ref().map(|_| "custom"))
            .field("report_dir", &self.report_dir)
            .finish()
    }
}

impl PartialEq for Config {
    /// Two configurations are equal when they run the same seeds the same
    /// way. Two custom replay hints, or two custom builder defaults, are
    /// equal only if they are the same closure.
    fn eq(&self, other: &Self) -> bool {
        self.seeds == other.seeds
            && self.check_determinism == other.check_determinism
            && self.check_determinism_seeds == other.check_determinism_seeds
            && self.check_coverage == other.check_coverage
            && self.jobs == other.jobs
            && self.warm_up == other.warm_up
            && self.env_prefix == other.env_prefix
            && same_closure(&self.replay_hint, &other.replay_hint)
            && self.report_dir == other.report_dir
            && same_closure(&self.configure, &other.configure)
    }
}

impl Eq for Config {}

/// Whether two optional closures are both unset or the same closure.
fn same_closure<T: ?Sized>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        _ => false,
    }
}

impl Config {
    /// Reads the configuration from the environment:
    ///
    /// - `COMPIO_SIM_SEED=<n>` runs seed `n` alone.
    /// - Otherwise `COMPIO_SIM_SEEDS` seeds run (default 4), starting at
    ///   `COMPIO_SIM_FIRST_SEED` (default 0).
    /// - `COMPIO_SIM_CHECK_DETERMINISM=1` runs each seed twice and compares.
    /// - `COMPIO_SIM_CHECK_DETERMINISM_SEEDS=<n>` limits that check to the
    ///   first `n` seeds; see [`Config::check_determinism_seeds`].
    /// - `COMPIO_SIM_COVERAGE=1` checks the coverage of the sweep; see
    ///   [`Config::check_coverage`].
    /// - `COMPIO_SIM_JOBS=<n>` runs up to `n` seeds at once, or one per CPU
    ///   with `0`; see [`Config::jobs`].
    /// - `COMPIO_SIM_REPORT=<dir>` writes each sweep's seeds and coverage to
    ///   `<dir>`; see [`Config::report_dir`].
    /// - `COMPIO_SIM_WARM_UP=1` runs the first seed once before the sweep;
    ///   see [`Config::warm_up`].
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
    /// `MYAPP_SIM_CHECK_DETERMINISM`, `MYAPP_SIM_CHECK_DETERMINISM_SEEDS`,
    /// `MYAPP_SIM_COVERAGE`, `MYAPP_SIM_JOBS`, `MYAPP_SIM_REPORT` and
    /// `MYAPP_SIM_WARM_UP`,
    /// with the meanings [`Config::from_env`] gives the `COMPIO_SIM_` ones, and
    /// a failed seed prints `replay with MYAPP_SIM_SEED=<seed> cargo test <name>`.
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
            check_determinism_seeds: number("CHECK_DETERMINISM_SEEDS"),
            check_coverage: flag("COVERAGE"),
            jobs: number("JOBS").map_or(DEFAULT_JOBS, |n| {
                jobs_for(usize::try_from(n).unwrap_or(usize::MAX))
            }),
            warm_up: flag("WARM_UP"),
            env_prefix: prefix.to_owned(),
            replay_hint: None,
            report_dir: lookup(&env_name(prefix, "REPORT"))
                .filter(|dir| !dir.trim().is_empty())
                .map(PathBuf::from),
            configure: None,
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

    /// Limits the determinism check to the first `n` seeds of the range; the
    /// rest run once. `None`, the default, checks every seed. A divergence
    /// usually shows on any seed, so a long sweep can check a few seeds and
    /// run the rest at half the cost.
    ///
    /// A range of one seed, such as a replay with `<PREFIX>_SEED`, is always
    /// checked, whatever `n` is. Without [`Config::check_determinism`] this
    /// has no effect.
    #[must_use]
    pub fn check_determinism_seeds(mut self, n: impl Into<Option<u64>>) -> Self {
        self.check_determinism_seeds = n.into();
        self
    }

    /// Whether `seed` runs twice to check that it replays.
    fn checks_determinism_of(&self, seed: u64) -> bool {
        if !self.check_determinism {
            return false;
        }
        let Some(sample) = self.check_determinism_seeds else {
            return true;
        };
        let single = self.seeds.end.saturating_sub(self.seeds.start) == 1;
        single || seed.saturating_sub(self.seeds.start) < sample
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

    /// Sets whether the first seed runs once, its result discarded, before
    /// the seeds that count. Off by default.
    ///
    /// Process-wide state made lazily on first use, such as a library's
    /// calibration or a registry in a `static`, is made inside the first run
    /// of a test binary and reused by every later one, so the first run
    /// differs from its replay and the determinism check fails, but only
    /// when that test happens to run first. The warm-up run makes that state
    /// before the sweep. A warm-up run that fails is reported on stderr and
    /// ignored. To make such state outside any simulation instead, see
    /// [`outside_simulation`](crate::outside_simulation).
    #[must_use]
    pub fn warm_up(mut self, warm_up: bool) -> Self {
        self.warm_up = warm_up;
        self
    }

    /// Sets how many seeds of a test may run at once, each on a thread of its
    /// own. Each seed is a simulation of its own, so for a test that keeps to
    /// the simulation this changes only how long a sweep takes: every seed
    /// still replays exactly, and a failing sweep still reports the lowest
    /// seed that failed. Seeds of several tests that run at once share the
    /// limit: past it, a test runs one seed at a time.
    ///
    /// Seeds then run in any order, and state that a test shares between its
    /// seeds, such as a `static`, sees several of them at once.
    ///
    /// `0` runs one seed per CPU. The default is 1, as seeds of one test may
    /// share more than the test shows: a test that reaches real files or
    /// ports (an [escape](crate::Escapes)) under a fixed name would see its
    /// seeds collide. With `--cfg compio_sim`, where the network and the
    /// disks are simulated, more jobs are safe for tests that keep to them.
    #[must_use]
    pub fn jobs(mut self, jobs: usize) -> Self {
        self.jobs = jobs_for(jobs);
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

    /// Sets defaults for every test's simulation: `f` adjusts the [`Builder`]
    /// of each seed before the test's own [`Test::configure`], so a setting
    /// the test makes itself wins. Use it for settings a whole project shares,
    /// such as [`Builder::time_limit`] or [`Builder::livelock_limit`]. It applies
    /// to [`Config::run_once`] too. Each call replaces the previous `f`.
    ///
    /// The seed is the runner's to set: one that `f` sets is replaced.
    #[must_use]
    pub fn configure<F>(mut self, f: F) -> Self
    where
        F: Fn(&mut Builder) + Send + Sync + 'static,
    {
        self.configure = Some(Arc::new(f));
        self
    }

    /// Sets a directory where each sweep that passes its seeds appends one
    /// line of JSON with the test's name, its seeds and its coverage: every
    /// `sometimes!` and `always!` reached, and every `buggify!` failpoint
    /// reached and fired (`--cfg compio_sim` only). A CI job can collect the
    /// lines to show what a run explored. The line is written whether or not
    /// [`Config::check_coverage`] is on, and before that check runs.
    ///
    /// Each test binary appends to `<dir>/<binary>.jsonl`, where `<binary>`
    /// is the name of its executable. The directory is created if needed.
    /// A line looks like this (on one line):
    ///
    /// ```json
    /// {"test":"leader_moves","seeds":{"start":0,"end":64},
    ///  "assertions":{"a request was retried":{"kind":"sometimes","reached":180,"true":71,"runs":64,"runs_true":40}},
    ///  "buggify":{"wal-read-next":{"reached":512,"fired":3,"runs":64,"runs_fired":3}}}
    /// ```
    ///
    /// The value a sweep returns, [`Sweep`], holds the same data.
    #[must_use]
    pub fn report_dir(mut self, dir: impl Into<Option<PathBuf>>) -> Self {
        self.report_dir = dir.into();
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

    /// Runs the async `body` under a fresh simulation for each seed, and
    /// returns what the sweep ran.
    ///
    /// # Panics
    ///
    /// See [`Config::run_test`].
    pub fn run<F, Fut>(&self, name: &str, body: F) -> Sweep
    where
        F: Fn() -> Fut + Sync,
        Fut: Future,
        Fut::Output: TestResult,
    {
        self.run_test(name, &AsyncTest(body))
    }

    /// Runs `test` under a fresh simulation for each seed, and returns what
    /// the sweep ran: its seeds and the coverage they added up to.
    ///
    /// # Panics
    ///
    /// Panics if a seed fails, deadlocks or (when checking) does not replay,
    /// or (when checking coverage) if a `sometimes!` was never true.
    /// A panic of the test is printed by the panic hook as usual, followed by
    /// the seed and how to replay it, and is then resumed. Also panics if
    /// the sweep cannot be written to [`Config::report_dir`].
    pub fn run_test<T: Test + Sync + ?Sized>(&self, name: &str, test: &T) -> Sweep {
        let mut report = coverage::Report::default();
        let test = WithDefaults {
            defaults: self.configure.as_deref(),
            test,
        };
        if self.warm_up && !self.seeds.is_empty() {
            let seed = self.seeds.start;
            let note = format!("(the warm-up run of seed {seed}, ignored)");
            let check = self.checks_determinism_of(seed);
            if run_seed(name, seed, &test, check, &note).is_err() {
                eprintln!("compio-sim: the warm-up run of `{name}` failed; running the seeds");
            }
            // The warm-up run's coverage does not count.
        }
        // Seeds end in seed order up to the first failure, which ends the
        // sweep.
        for end in self.sweep(name, &test) {
            match end {
                SeedEnd::Passed(seed_report) => report.merge(&seed_report),
                SeedEnd::Panicked(payload) => resume_unwind(payload),
                SeedEnd::Diverged(message) => panic!("{message}"),
            }
        }
        let sweep = Sweep {
            seeds: self.seeds.clone(),
            report,
        };
        if let Some(dir) = &self.report_dir {
            write_sweep(dir, name, &sweep);
        }
        if self.check_coverage && !sweep.report.is_empty() {
            eprintln!(
                "compio-sim: coverage of `{name}` over {} seeds:\n{}",
                self.seeds.end - self.seeds.start,
                sweep.report
            );
            let never = sweep.report.never_hit();
            assert!(
                never.is_empty(),
                "compio-sim: `{name}` never made these `sometimes!` true: {never:?}"
            );
        }
        sweep
    }

    /// Runs the async `body` once, under a fresh simulation with the first
    /// seed of [`Config::seeds`](Config#structfield.seeds), and returns its
    /// value. Use it for code that needs a simulation's result rather than a
    /// pass or a failure, such as a body that takes ownership of what it uses.
    ///
    /// The seed is chosen as for a sweep, so `<PREFIX>_SEED=<n>` runs it with
    /// seed `n`, and a failure prints the usual replay line. `body` runs once,
    /// so the determinism check does not apply, and the coverage check does
    /// not either. Like each seed of a sweep, it runs on a thread of its own.
    ///
    /// # Panics
    ///
    /// Panics if the simulation cannot finish, such as on a deadlock, or if a
    /// forced `buggify!` failpoint is never reached. A panic of `body` is
    /// printed by the panic hook as usual, followed by the seed and how to
    /// replay it, and is then resumed.
    pub fn run_once<F, Fut>(&self, name: &str, body: F) -> Fut::Output
    where
        F: FnOnce() -> Fut + Send,
        Fut: Future,
        Fut::Output: Send,
    {
        let seed = self.seeds.start;
        let replay = self.replay_line(seed, name, Determinism::Unchecked);
        crate::on_fresh_thread(|| self.run_once_here(name, seed, &replay, body))
    }

    /// Runs `body` once on this thread for [`Config::run_once`].
    fn run_once_here<F, Fut>(&self, name: &str, seed: u64, replay: &str, body: F) -> Fut::Output
    where
        F: FnOnce() -> Fut,
        Fut: Future,
    {
        // Catch the panic to report the seed that failed, then re-raise it.
        #[allow(clippy::disallowed_methods, reason = "reports the failing seed")]
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let mut builder = Builder::new();
            builder.seed(seed);
            if let Some(defaults) = &self.configure {
                defaults(&mut builder);
                builder.seed(seed);
            }
            let mut sim = builder
                .build()
                .expect("compio-sim: failed to build the runtime");
            let value = sim.block_on(body())?;
            sim.check_forced()?;
            Ok::<_, Error>(value)
        }));
        match outcome {
            Ok(Ok(value)) => value,
            Ok(Err(e)) => panic!("compio-sim: `{name}` failed with seed {seed}: {e}\n{replay}"),
            Err(payload) => {
                eprintln!("compio-sim: `{name}` failed with seed {seed}\n{replay}");
                resume_unwind(payload)
            }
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

/// A test with [`Config::configure`]'s defaults applied before its own.
struct WithDefaults<'a, T: ?Sized> {
    defaults: Option<&'a (dyn Fn(&mut Builder) + Send + Sync)>,
    test: &'a T,
}

impl<T: Test + ?Sized> Test for WithDefaults<'_, T> {
    fn configure(&self, builder: &mut Builder) {
        if let Some(defaults) = self.defaults {
            defaults(builder);
        }
        self.test.configure(builder);
    }

    fn run(&self, sim: &mut Sim) -> Result<(), Error> {
        self.test.run(sim)
    }
}

/// How one seed of a sweep ended.
enum SeedEnd {
    /// It passed (both runs, when checking determinism), with its coverage.
    Passed(coverage::Report),
    /// The test panicked; the panic hook already printed it.
    Panicked(Box<dyn Any + Send>),
    /// Its two runs differed, as the message says.
    Diverged(String),
}

impl SeedEnd {
    fn passed(&self) -> bool {
        matches!(self, Self::Passed(_))
    }
}

/// Seeds running now in the whole process, over every sweep.
// Sweeps run on the threads of the test harness, so the count is shared
// between threads.
static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// How long a sweep's extra worker waits before it looks for a free slot
/// again.
const SLOT_POLL: Duration = Duration::from_millis(5);

/// The number of seeds a sweep runs at once unless told otherwise.
const DEFAULT_JOBS: usize = 1;

/// The seeds to run at once for `jobs`, where 0 means one per CPU.
fn jobs_for(jobs: usize) -> usize {
    if jobs == 0 {
        thread::available_parallelism().map_or(1, NonZeroUsize::get)
    } else {
        jobs
    }
}

/// A slot in [`RUNNING`], given back on drop.
struct Slot;

impl Slot {
    /// Takes a slot whatever the count, for the one worker every sweep has.
    fn take() -> Self {
        RUNNING.fetch_add(1, Ordering::AcqRel);
        Self
    }

    /// Takes a slot if fewer than `limit` seeds are running.
    fn try_take(limit: usize) -> Option<Self> {
        let mut running = RUNNING.load(Ordering::Acquire);
        while running < limit {
            match RUNNING.compare_exchange_weak(
                running,
                running + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self),
                Err(now) => running = now,
            }
        }
        None
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        RUNNING.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Config {
    /// Runs the seeds, up to [`Config::jobs`] at once, and returns how they
    /// ended in seed order, up to and including the lowest one that failed.
    ///
    /// Workers take seeds in increasing order, so when a seed fails, every
    /// lower seed has been taken and still runs to its end; higher seeds not
    /// started yet are skipped.
    fn sweep<T: Test + Sync + ?Sized>(&self, name: &str, test: &T) -> Vec<SeedEnd> {
        let first = self.seeds.start;
        let count = usize::try_from(self.seeds.end.saturating_sub(first)).unwrap_or(usize::MAX);
        let workers = self.jobs.min(count);
        if workers <= 1 {
            let mut ends = Vec::new();
            for seed in self.seeds.clone() {
                let end = self.check_seed(name, seed, test);
                let passed = end.passed();
                ends.push(end);
                if !passed {
                    break;
                }
            }
            return ends;
        }

        let next = AtomicUsize::new(0);
        let lowest_failure = AtomicUsize::new(usize::MAX);
        let (sender, receiver) = mpsc::channel();
        // Workers carry the test's thread name, as the seeds' threads do.
        let thread_name = thread::current().name().map(str::to_owned);
        thread::scope(|scope| {
            for worker in 0..workers {
                let sender = sender.clone();
                let (next, lowest_failure) = (&next, &lowest_failure);
                let mut builder = thread::Builder::new();
                if let Some(thread_name) = &thread_name {
                    builder = builder.name(thread_name.clone());
                }
                let work = move || {
                    loop {
                        if next.load(Ordering::Acquire) >= count {
                            return;
                        }
                        let slot = if worker == 0 {
                            Slot::take()
                        } else if let Some(slot) = Slot::try_take(self.jobs) {
                            slot
                        } else {
                            thread::park_timeout(SLOT_POLL);
                            continue;
                        };
                        let index = next.fetch_add(1, Ordering::AcqRel);
                        if index >= count || index > lowest_failure.load(Ordering::Acquire) {
                            return;
                        }
                        let end = self.check_seed(name, first + index as u64, test);
                        drop(slot);
                        if !end.passed() {
                            lowest_failure.fetch_min(index, Ordering::AcqRel);
                        }
                        if sender.send((index, end)).is_err() {
                            return;
                        }
                    }
                };
                builder
                    .spawn_scoped(scope, work)
                    .expect("compio-sim: failed to start a thread for the sweep");
            }
        });
        drop(sender);
        let mut ends: BTreeMap<usize, SeedEnd> = receiver.into_iter().collect();
        let stop = lowest_failure.load(Ordering::Acquire);
        let mut ordered = Vec::with_capacity(ends.len());
        for index in 0..count.min(stop.saturating_add(1)) {
            match ends.remove(&index) {
                Some(end) => ordered.push(end),
                None => break,
            }
        }
        ordered
    }

    /// Runs `seed`, twice when checking determinism, and says how it ended.
    fn check_seed<T: Test + Sync + ?Sized>(&self, name: &str, seed: u64, test: &T) -> SeedEnd {
        let replay = self.replay_line(seed, name, Determinism::Unchecked);
        // One flag: a seed the sample checks runs twice, and its builder
        // checks what is known to break replay (`Builder::check_determinism`).
        let check = self.checks_determinism_of(seed);
        let (first, first_datagrams, report) = match run_seed(name, seed, test, check, &replay) {
            Ok(run) => run,
            Err(payload) => return SeedEnd::Panicked(payload),
        };
        if check {
            let (second, second_datagrams, _) = match run_seed(name, seed, test, check, &replay) {
                Ok(run) => run,
                Err(payload) => return SeedEnd::Panicked(payload),
            };
            let replay = self.replay_line(seed, name, Determinism::Failed);
            if let Some(report) = first.divergence_report(&second) {
                return SeedEnd::Diverged(format!(
                    "compio-sim: `{name}` is not deterministic with seed {seed}, \
                     {report}\n{replay}"
                ));
            }
            if first_datagrams != second_datagrams {
                return SeedEnd::Diverged(format!(
                    "compio-sim: `{name}` is not deterministic with seed {seed}: the two \
                     runs sent different UDP payloads\n{replay}"
                ));
            }
        }
        SeedEnd::Passed(report)
    }
}

/// Runs one seed on a thread of its own.
///
/// Some state is made once per thread from the OS's random source: the
/// keys of `std`'s hash maps and `rand`'s thread generator. On a new thread
/// it is made inside the simulation, from the seed, so two runs of a seed
/// iterate their hash maps in the same order.
/// See [`on_fresh_thread`](crate::on_fresh_thread).
fn run_seed<T: Test + Sync + ?Sized>(
    name: &str,
    seed: u64,
    test: &T,
    check: bool,
    replay: &str,
) -> thread::Result<(Trace, u64, coverage::Report)> {
    crate::fresh_thread::on_fresh_thread_caught(|| run_seed_here(name, seed, test, check, replay))
}

/// Runs one seed on this thread. Returns its trace, the digest of the UDP
/// payloads it sent (zero without `--cfg compio_sim`) and its coverage.
/// A failure prints `replay`, the line that tells how to replay the seed.
fn run_seed_here<T: Test + ?Sized>(
    name: &str,
    seed: u64,
    test: &T,
    check: bool,
    replay: &str,
) -> (Trace, u64, coverage::Report) {
    // Catch the panic to report the seed that failed, then re-raise it.
    #[allow(clippy::disallowed_methods, reason = "reports the failing seed")]
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        let mut builder = Builder::new();
        builder.seed(seed);
        test.configure(&mut builder);
        builder.seed(seed);
        if check {
            builder.check_determinism(true);
        }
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

/// What a sweep ran: the seeds, all of which passed, and the coverage they
/// added up to. [`Config::run`] and [`Config::run_test`] return it, and
/// [`Config::report_dir`] writes it as JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Sweep {
    /// The seeds that ran.
    pub seeds: Range<u64>,
    /// How often each assertion and `buggify!` failpoint was reached and
    /// true, over every seed.
    pub report: coverage::Report,
}

/// Appends `sweep` of the test `name` to its binary's file in `dir`.
fn write_sweep(dir: &Path, name: &str, sweep: &Sweep) {
    let binary = env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "compio-sim".to_owned());
    let path = dir.join(format!("{binary}.jsonl"));
    let line = sweep_json(name, sweep);
    // One write per line, so the lines of tests that end at once don't mix.
    let written = std::fs::create_dir_all(dir).and_then(|()| {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?
            .write_all(line.as_bytes())
    });
    if let Err(e) = written {
        panic!(
            "compio-sim: cannot write the sweep of `{name}` to {}: {e}",
            path.display()
        );
    }
}

/// The JSON line, ending in a newline, that [`Config::report_dir`] writes.
fn sweep_json(name: &str, sweep: &Sweep) -> String {
    let assertions: Vec<String> = sweep
        .report
        .sites()
        .iter()
        .map(|(site, counts)| {
            let kind = if counts.always { "always" } else { "sometimes" };
            format!(
                "{}:{{\"kind\":\"{kind}\",\"reached\":{},\"true\":{},\"runs\":{},\"runs_true\":{}}}",
                json_string(site),
                counts.reached,
                counts.hit,
                counts.runs,
                counts.runs_hit
            )
        })
        .collect();
    let failpoints: Vec<String> = sweep
        .report
        .buggify()
        .iter()
        .map(|(site, counts)| {
            format!(
                "{}:{{\"reached\":{},\"fired\":{},\"runs\":{},\"runs_fired\":{}}}",
                json_string(site),
                counts.reached,
                counts.hit,
                counts.runs,
                counts.runs_hit
            )
        })
        .collect();
    format!(
        "{{\"test\":{},\"seeds\":{{\"start\":{},\"end\":{}}},\"assertions\":{{{}}},\"buggify\":{{{}}}}}\n",
        json_string(name),
        sweep.seeds.start,
        sweep.seeds.end,
        assertions.join(","),
        failpoints.join(",")
    )
}

/// `text` as a JSON string, quoted and escaped.
fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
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
        let (seeds, message) = failing_run(&Config::default().seeds(2..4).jobs(1));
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
                && message.ends_with("\nreplay with MYAPP_SIM_SEED=4 cargo test stuck"),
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
}
