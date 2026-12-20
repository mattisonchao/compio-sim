//! Reachability assertions and the coverage they add up to over many seeds.
//!
//! [`sometimes!`](crate::sometimes) marks a state that some run should reach:
//! a leader change, a retry, a read that raced a write. One run proves
//! nothing, so the runner adds up every seed of a sweep and, with
//! `COMPIO_SIM_COVERAGE=1`, fails the sweep when a condition was reached but
//! never true. [`always!`](crate::always) is the opposite: a condition that
//! must hold every time, which fails the run at once.
//!
//! ```
//! let mut sim = compio_sim::Builder::new().build().unwrap();
//! sim.block_on(async {
//!     let retries = compio_sim::rand::below(3);
//!     compio_sim::sometimes!(retries > 0, "a request was retried");
//!     compio_sim::always!(retries < 3, "at most two retries");
//! })
//! .unwrap();
//! ```

use std::collections::BTreeMap;
use std::fmt;

use crate::context;

/// How often each assertion was reached and true, in one run or a sweep.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    sites: BTreeMap<String, Site>,
}

/// The counts of one named assertion.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Site {
    /// Whether it is an `always!`, rather than a `sometimes!`.
    pub always: bool,
    /// Times the assertion was evaluated.
    pub reached: u64,
    /// Times its condition was true.
    pub hit: u64,
    /// Runs in which it was evaluated.
    pub runs: u64,
    /// Runs in which its condition was true at least once.
    pub runs_hit: u64,
}

impl Report {
    /// The counts of every assertion, by name.
    #[must_use]
    pub fn sites(&self) -> &BTreeMap<String, Site> {
        &self.sites
    }

    /// The `sometimes!` assertions that were reached but never true.
    #[must_use]
    pub fn never_hit(&self) -> Vec<&str> {
        self.sites
            .iter()
            .filter(|(_, s)| !s.always && s.hit == 0)
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// Whether no assertion was reached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sites.is_empty()
    }

    fn record(&mut self, name: &str, always: bool, cond: bool) {
        let site = self.sites.entry(name.to_owned()).or_default();
        site.always |= always;
        site.reached += 1;
        site.hit += u64::from(cond);
        site.runs = 1;
        site.runs_hit |= u64::from(cond);
    }

    /// Adds the counts of another run or sweep.
    pub fn merge(&mut self, other: &Report) {
        for (name, theirs) in &other.sites {
            let ours = self.sites.entry(name.clone()).or_default();
            ours.always |= theirs.always;
            ours.reached += theirs.reached;
            ours.hit += theirs.hit;
            ours.runs += theirs.runs;
            ours.runs_hit += theirs.runs_hit;
        }
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (name, site) in &self.sites {
            let kind = if site.always { "always" } else { "sometimes" };
            let mark = if !site.always && site.hit == 0 {
                "  NEVER TRUE"
            } else {
                ""
            };
            writeln!(
                f,
                "  {kind:9} {name:?}: true {}/{} times, in {}/{} runs{mark}",
                site.hit, site.reached, site.runs_hit, site.runs
            )?;
        }
        Ok(())
    }
}

/// The coverage the running simulation has recorded so far, or `None`
/// outside a simulation.
#[must_use]
pub fn current() -> Option<Report> {
    context::try_with(|shared| shared.coverage.borrow().clone())
}

/// Takes the coverage of the running simulation, leaving it empty.
pub(crate) fn take() -> Report {
    context::with(|shared| std::mem::take(&mut *shared.coverage.borrow_mut()))
}

#[doc(hidden)]
pub fn __sometimes(cond: bool, name: &str) {
    context::try_with(|shared| shared.coverage.borrow_mut().record(name, false, cond));
}

#[doc(hidden)]
#[track_caller]
pub fn __always(cond: bool, name: &str) {
    context::try_with(|shared| shared.coverage.borrow_mut().record(name, true, cond));
    if !cond {
        panic!("compio-sim: `always!` assertion {name:?} failed");
    }
}

/// Records whether `cond` holds at a state that some run should reach.
///
/// It never fails a run. Over a sweep the runner adds up the counts per
/// `name`; with `COMPIO_SIM_COVERAGE=1` the sweep fails if a `name` was
/// reached but never true, and prints the [`Report`](crate::coverage::Report).
/// Outside a simulation it does nothing.
#[macro_export]
macro_rules! sometimes {
    ($cond:expr, $name:expr $(,)?) => {
        $crate::coverage::__sometimes($cond, $name)
    };
}

/// Fails the run if `cond` is false, and counts it under `name` in the
/// [coverage](crate::coverage) report.
///
/// Unlike `assert!`, it shows in the report how often the condition was
/// checked, so an `always!` that is never reached stands out.
#[macro_export]
macro_rules! always {
    ($cond:expr, $name:expr $(,)?) => {
        $crate::coverage::__always($cond, $name)
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_adds_runs() {
        let mut a = Report::default();
        a.record("x", false, false);
        a.record("x", false, true);
        let mut b = Report::default();
        b.record("x", false, false);
        let mut sweep = Report::default();
        sweep.merge(&a);
        sweep.merge(&b);
        let x = sweep.sites()["x"];
        assert_eq!((x.reached, x.hit, x.runs, x.runs_hit), (3, 1, 2, 1));
        assert!(sweep.never_hit().is_empty());
        sweep.record("y", false, false);
        assert_eq!(sweep.never_hit(), ["y"]);
    }
}
