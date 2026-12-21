//! A fault workload that breaks TCP connections at random (`--cfg
//! compio_sim`).

use std::future::pending;
use std::time::Duration;

use super::{FAULTS, between};
use crate::net::{self, TcpFailure};
use crate::workload::{Workload, WorkloadCx, WorkloadResult};

/// Breaks TCP connections between machines at random for the start phase:
/// each segment breaks its connection with a rate drawn up to the
/// configured maximum, and a broken link refuses connections for a repair
/// time drawn up to the longest; see [`TcpFailure`].
///
/// Not in [`Faults::builtin`](super::Faults::builtin): add it where the
/// system under test should survive connections that drop mid-stream.
///
/// ```no_run
/// use std::time::Duration;
///
/// use compio_sim::workload::Faults;
/// use compio_sim::workload::faults::ConnectionFailures;
///
/// let faults = Faults::none().fault(
///     ConnectionFailures::new()
///         .max_rate(0.01)
///         .repair(Duration::from_secs(2)),
/// );
/// ```
#[derive(Debug, Clone)]
pub struct ConnectionFailures {
    rate: f64,
    repair: Duration,
}

impl Default for ConnectionFailures {
    fn default() -> Self {
        Self::new()
    }
}

impl ConnectionFailures {
    /// A rate up to 0.1 % of segments; links repaired within 1 s.
    #[must_use]
    pub fn new() -> Self {
        Self {
            rate: 0.001,
            repair: Duration::from_secs(1),
        }
    }

    /// Sets the largest rate at which a segment breaks its connection.
    ///
    /// # Panics
    ///
    /// Panics if `p` is not between 0 and 1.
    #[must_use]
    pub fn max_rate(mut self, p: f64) -> Self {
        assert!(
            (0.0..=1.0).contains(&p),
            "compio-sim: a TCP failure rate must be between 0 and 1, not {p}"
        );
        self.rate = p;
        self
    }

    /// Sets the longest time a broken link takes to repair.
    #[must_use]
    pub fn repair(mut self, max: Duration) -> Self {
        self.repair = max;
        self
    }
}

impl Workload for ConnectionFailures {
    fn name(&self) -> String {
        "ConnectionFailures".into()
    }

    async fn start(&mut self, _: &WorkloadCx) -> WorkloadResult {
        let repair = between((Duration::ZERO, self.repair));
        net::set_tcp_failure(
            TcpFailure::new()
                .rate(FAULTS.f64() * self.rate)
                .repair(Duration::ZERO, repair),
        );
        pending().await
    }
}
