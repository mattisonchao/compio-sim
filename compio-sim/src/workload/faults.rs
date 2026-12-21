//! Built-in fault workloads, and [`Faults`], the set a [`TestSpec`] draws
//! from.
//!
//! Each fault workload injects faults in the start phase only, with every
//! choice drawn from the seed, and the run undoes them at quiescence, except
//! that clock skews stay into the check phase (see [`ClockSkew`]). They are
//! plain [`Workload`]s, so a test can write its own the same way.
//!
//! | Workload | Faults |
//! |---|---|
//! | [`Attrition`] | process kills and restarts, machine power losses and reboots, datacenter losses, within safety limits |
//! | [`ClockSkew`] | machine wall clocks ahead or behind |
//! | `Partitions` | symmetric and one-way partitions, and isolated datacenters (`--cfg compio_sim`) |
//! | `Clogging` | clogged links and added latency (`--cfg compio_sim`) |
//! | `Resets` | TCP connections reset (`--cfg compio_sim`) |
//! | `ConnectionFailures` | TCP connections broken at random, links refusing connections until repaired (`--cfg compio_sim`; not in [`Faults::builtin`]) |
//! | `DatagramChaos` | UDP loss, duplication and reordering (`--cfg compio_sim`) |
//! | `NatRebinding` | UDP flows moved to a new source port or address (`--cfg compio_sim`; not in [`Faults::builtin`]) |
//! | `DiskFailures` | failed fsyncs, latent read errors, slow disks, cancelled writes that land (`--cfg compio_sim`) |
//!
//! [`TestSpec`]: super::TestSpec

mod attrition;
mod clock_skew;
#[cfg(compio_sim)]
mod connections;
#[cfg(compio_sim)]
mod sim;

use std::fmt;
use std::time::Duration;

use super::{DynWorkload, Workload};
use crate::rand;

/// The stream every fault decision is drawn from.
const FAULTS: rand::In = rand::In(crate::Stream::Faults);

/// Fault workloads, each on with a probability per seed.
#[derive(Default)]
pub struct Faults {
    entries: Vec<(Box<dyn DynWorkload>, f64)>,
}

impl fmt::Debug for Faults {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.entries.iter().map(|(w, p)| (w.name(), p)))
            .finish()
    }
}

impl Faults {
    /// No faults.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    /// Every built-in fault workload with its default settings, each on
    /// with probability `p` per seed. Without `--cfg compio_sim` only
    /// [`Attrition`] and [`ClockSkew`] apply.
    ///
    /// `DiskFailures` is left out: data a disk corrupts or forgets breaks
    /// stores that are right to trust their disk. Add it when the system
    /// under test is meant to survive it.
    #[must_use]
    pub fn builtin(p: f64) -> Self {
        let faults = Self::none()
            .maybe(Attrition::new(), p)
            .maybe(ClockSkew::new(), p);
        #[cfg(compio_sim)]
        let faults = faults
            .maybe(Partitions::new(), p)
            .maybe(Clogging::new(), p)
            .maybe(Resets::new(), p)
            .maybe(DatagramChaos::new(), p);
        faults
    }

    /// Every built-in fault workload, each on for half the seeds (swarm
    /// testing): see [`builtin`](Self::builtin).
    #[must_use]
    pub fn random() -> Self {
        Self::builtin(0.5)
    }

    /// Adds `fault`, on in every seed.
    #[must_use]
    pub fn fault(self, fault: impl Workload) -> Self {
        self.maybe(fault, 1.0)
    }

    /// Adds `fault`, on with probability `p` per seed.
    #[must_use]
    pub fn maybe(mut self, fault: impl Workload, p: f64) -> Self {
        self.entries.push((Box::new(fault), p));
        self
    }

    pub(crate) fn extend(&mut self, other: Faults) {
        self.entries.extend(other.entries);
    }

    pub(crate) fn into_entries(self) -> Vec<(Box<dyn DynWorkload>, f64)> {
        self.entries
    }
}

/// A uniformly random duration in `range`.
fn between((min, max): (Duration, Duration)) -> Duration {
    if max <= min {
        return min;
    }
    let span = (max - min).as_nanos().min(u128::from(u64::MAX)) as u64;
    min + Duration::from_nanos(FAULTS.below(span.saturating_add(1)))
}

pub use self::attrition::Attrition;
pub use self::clock_skew::ClockSkew;
#[cfg(compio_sim)]
pub use self::connections::ConnectionFailures;
#[cfg(compio_sim)]
pub use self::sim::{Clogging, DatagramChaos, DiskFailures, NatRebinding, Partitions, Resets};
