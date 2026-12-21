//! The one-way latency of messages on the simulated network: its bounds and
//! distribution, for every link and for single links.

use std::time::Duration;

use super::{Group, with};
use crate::world::net as world;

/// How a message's latency is drawn between its bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum LatencyDistribution {
    /// Every latency from min to max is as likely as any other. The
    /// default.
    #[default]
    Uniform,
    /// Min plus an exponentially distributed extra with the given mean,
    /// capped at max: most messages arrive soon after min, a few much
    /// later (a long tail).
    Exponential {
        /// The mean of the extra over min.
        mean: Duration,
    },
}

/// The one-way latency of messages on a link: the bounds it is drawn
/// between, and how.
///
/// Each message (a TCP segment or a UDP datagram) draws its own latency
/// from the seed as it is sent. A stream's segments still arrive in order,
/// so one may wait behind a slower one sent before it.
/// [`add_latency`](super::add_latency) and [`clog`](super::clog) add to
/// the drawn latency.
///
/// ```no_run
/// use std::time::Duration;
///
/// use compio_sim::machine;
/// use compio_sim::net::{self, Latency, LatencyDistribution};
///
/// # compio_sim::Builder::new().build().unwrap().block_on(async {
/// let (east, west) = (machine::add_datacenter(), machine::add_datacenter());
/// // 40 ms between the datacenters, with a long tail up to a second.
/// net::set_latency_between(
///     east,
///     west,
///     Latency::new(Duration::from_millis(40), Duration::from_secs(1)).distribution(
///         LatencyDistribution::Exponential {
///             mean: Duration::from_millis(5),
///         },
///     ),
/// );
/// # }).unwrap();
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Latency {
    /// The least latency a message has.
    pub min: Duration,
    /// The most latency a message has.
    pub max: Duration,
    /// How it is drawn between them.
    pub distribution: LatencyDistribution,
}

impl Latency {
    /// Latencies drawn uniformly from `min` to `max`.
    ///
    /// # Panics
    ///
    /// Panics if `min` is greater than `max`.
    #[must_use]
    pub fn new(min: Duration, max: Duration) -> Self {
        assert!(
            min <= max,
            "compio-sim: latency min {min:?} is greater than max {max:?}"
        );
        Self {
            min,
            max,
            distribution: LatencyDistribution::Uniform,
        }
    }

    /// The same latency for every message, with nothing drawn.
    #[must_use]
    pub fn fixed(latency: Duration) -> Self {
        Self::new(latency, latency)
    }

    /// Sets how latencies are drawn between the bounds.
    #[must_use]
    pub fn distribution(mut self, distribution: LatencyDistribution) -> Self {
        self.distribution = distribution;
        self
    }
}

/// Draws the latency of every message as `latency` says from now on, in
/// place of [`Builder::net_latency`](crate::Builder::net_latency) and
/// [`Builder::net_latency_distribution`](crate::Builder::net_latency_distribution).
/// Links set with [`set_latency_between`] keep their own.
///
/// This is configuration, not a fault: [`heal_all`](super::heal_all) keeps
/// it.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn set_latency(latency: Latency) {
    with(|st| world::set_latency(st, latency));
}

/// Draws the latency of messages between `a` and `b`, both ways, as
/// `latency` says from now on, in place of the global setting:
/// [`Latency::fixed`] fixes it, and [`Latency::new`] bounds it. Messages
/// within `a`, or within `b`, and within one machine keep the global
/// setting. `None` gives the links the global setting back.
///
/// This is configuration, not a fault: [`heal_all`](super::heal_all) keeps
/// it.
///
/// # Panics
///
/// Panics when called outside a simulation.
pub fn set_latency_between(
    a: impl Into<Group>,
    b: impl Into<Group>,
    latency: impl Into<Option<Latency>>,
) {
    let (a, b) = (a.into().hosts(), b.into().hosts());
    let latency = latency.into();
    with(|st| world::set_latency_between(st, &a, &b, latency));
}
