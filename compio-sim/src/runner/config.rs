//! The configuration of a sweep: which seeds run and how.

use std::env;
use std::fmt::{self, Debug};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use crate::Builder;

use super::slot::{DEFAULT_JOBS, jobs_for};
use super::{DEFAULT_ENV_PREFIX, DEFAULT_SEEDS};

/// Makes the line that tells how to replay a failed seed, from the seed and
/// the test's name.
type ReplayHint = Arc<dyn Fn(u64, &str) -> String + Send + Sync>;

/// Adjusts every test's [`Builder`] before the test's own
/// [`Test::configure`](super::Test::configure).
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
    /// Whether seed `u64::MAX` runs too, after `seeds`, which as a half-open
    /// range can't end after it.
    pub(super) through_max: bool,
    pub(super) check_coverage: bool,
    pub(super) jobs: usize,
    pub(super) warm_up: bool,
    pub(super) env_prefix: String,
    replay_hint: Option<ReplayHint>,
    pub(super) configure: Option<Configure>,
    pub(super) report_dir: Option<PathBuf>,
}

impl Default for Config {
    /// Seeds 0 to 3, without the determinism check, with replay hints that
    /// name the `COMPIO_SIM_` variables.
    fn default() -> Self {
        Self {
            seeds: 0..DEFAULT_SEEDS,
            check_determinism: false,
            check_determinism_seeds: None,
            through_max: false,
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
            .field("through_max", &self.through_max)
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
            && self.through_max == other.through_max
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
    /// A variable set to nothing counts as unset. A sweep that reaches the
    /// last seed, `u64::MAX`, runs it too.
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
    /// their values from `lookup`. A variable set to nothing counts as unset.
    pub(super) fn from_lookup(prefix: &str, lookup: impl Fn(&str) -> Option<String>) -> Self {
        let number = |suffix: &str| {
            let name = env_name(prefix, suffix);
            lookup(&name)
                .filter(|value| !value.trim().is_empty())
                .map(|value| parse_u64(&name, &value))
        };
        let flag = |suffix: &str| lookup(&env_name(prefix, suffix)).is_some_and(|v| is_set(&v));
        let (first, count) = match number("SEED") {
            Some(seed) => (seed, 1),
            None => (
                number("FIRST_SEED").unwrap_or(0),
                number("SEEDS").unwrap_or(DEFAULT_SEEDS),
            ),
        };
        // A sweep that reaches the last seed runs it too, outside the range.
        let (seeds, through_max) = match first.checked_add(count) {
            Some(end) => (first..end, false),
            None => (first..u64::MAX, true),
        };
        Self {
            seeds,
            through_max,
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

    /// Sets the seeds to run. A sweep of no seeds fails.
    #[must_use]
    pub fn seeds(mut self, seeds: Range<u64>) -> Self {
        self.seeds = seeds;
        self.through_max = false;
        self
    }

    /// Sets whether each seed runs twice, failing at the first event where the
    /// two [`Trace`](crate::Trace)s differ.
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
    pub(super) fn checks_determinism_of(&self, seed: u64) -> bool {
        if !self.check_determinism {
            return false;
        }
        let Some(sample) = self.check_determinism_seeds else {
            return true;
        };
        let single = self.seed_count() == 1;
        single || seed.saturating_sub(self.first_seed()) < sample
    }

    /// The first seed the sweep runs.
    pub(super) fn first_seed(&self) -> u64 {
        if self.seeds.is_empty() && self.through_max {
            u64::MAX
        } else {
            self.seeds.start
        }
    }

    /// How many seeds the sweep runs, from [`Config::first_seed`] on.
    pub(super) fn seed_count(&self) -> u64 {
        let count = self.seeds.end.saturating_sub(self.seeds.start);
        // `seeds` ends before `u64::MAX`, so it holds fewer than `u64::MAX`
        // seeds and one more fits.
        count + u64::from(self.through_max)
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
    /// of each seed before the test's own
    /// [`Test::configure`](super::Test::configure), so a setting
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
    /// The value a sweep returns, [`Sweep`](super::Sweep), holds the same data.
    #[must_use]
    pub fn report_dir(mut self, dir: impl Into<Option<PathBuf>>) -> Self {
        self.report_dir = dir.into();
        self
    }

    /// The line that tells how to replay `seed` of the test `name`, naming
    /// the determinism check if `determinism` says it failed.
    pub(super) fn replay_line(&self, seed: u64, name: &str, determinism: Determinism) -> String {
        if let Some(hint) = &self.replay_hint {
            return hint(seed, name);
        }
        let seed_var = env_name(&self.env_prefix, "SEED");
        match determinism {
            Determinism::Unchecked => {
                format!("replay with {seed_var}={seed} cargo test {name}{CFG_NOTE}")
            }
            Determinism::Failed => {
                let check_var = env_name(&self.env_prefix, "CHECK_DETERMINISM");
                format!("replay with {seed_var}={seed} {check_var}=1 cargo test {name}{CFG_NOTE}")
            }
        }
    }
}

/// Follows the default replay line in a build with `--cfg compio_sim`: the
/// command alone rebuilds without it (unless `build.rustflags` sets it),
/// and then runs no simulated test and passes (#254). A line from
/// [`Config::replay_hint`] is the project's own and gets none.
pub(super) const CFG_NOTE: &str = if cfg!(compio_sim) {
    "\n(built with --cfg compio_sim: keep the same RUSTFLAGS, or the replay runs no simulated test)"
} else {
    ""
};

/// Whether a failed seed's replay line should turn the determinism check on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Determinism {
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
