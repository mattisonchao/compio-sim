//! [`ClockSkew`]: moves machine wall clocks ahead or behind.

use std::time::Duration;

use compio::time::sleep;

use super::{FAULTS, between};
use crate::workload::{Workload, WorkloadCx, WorkloadResult};

/// Moves the wall clocks of machines ahead or behind.
///
/// Every interval it sets the skew of a random machine of the cluster to a
/// value drawn up to the maximum either way. Monotonic time is not skewed.
/// The skews stay after the start phase: quiescence does not reset them, so
/// the check phase runs on skewed wall clocks too. A check that needs true
/// time can set each machine's skew back to zero first with
/// [`set_clock_skew`](crate::time::set_clock_skew).
#[derive(Debug, Clone)]
pub struct ClockSkew {
    interval: (Duration, Duration),
    max: Duration,
}

impl Default for ClockSkew {
    fn default() -> Self {
        Self::new()
    }
}

impl ClockSkew {
    /// A change every 1 to 10 s, up to 5 s either way.
    #[must_use]
    pub fn new() -> Self {
        Self {
            interval: (Duration::from_secs(1), Duration::from_secs(10)),
            max: Duration::from_secs(5),
        }
    }

    /// Sets the range the time between changes is drawn from.
    #[must_use]
    pub fn interval(mut self, min: Duration, max: Duration) -> Self {
        self.interval = (min, max);
        self
    }

    /// Sets the largest skew either way.
    #[must_use]
    pub fn max(mut self, max: Duration) -> Self {
        self.max = max;
        self
    }
}

impl Workload for ClockSkew {
    fn name(&self) -> String {
        "ClockSkew".into()
    }

    async fn start(&mut self, cx: &WorkloadCx) -> WorkloadResult {
        let machines = cx.all_machines();
        let max = i64::try_from(self.max.as_nanos()).unwrap_or(i64::MAX);
        loop {
            sleep(between(self.interval)).await;
            let Some(m) = FAULTS.choose(&machines) else {
                continue;
            };
            let skew = between((Duration::ZERO, self.max)).as_nanos() as i64;
            let skew = if FAULTS.chance(0.5) { skew } else { -skew };
            crate::time::set_clock_skew(*m, skew.clamp(-max, max));
        }
    }
}
