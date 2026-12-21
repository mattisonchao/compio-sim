//! Where a run that stops at a deadline stops.

use std::time::Duration;

use super::Sim;

impl Sim {
    /// Whether the run loop stops before the next timer or event, `next`
    /// from now, because it falls after `deadline`.
    ///
    /// The clock then moves to the deadline (or to the time limit, if that
    /// comes first) without a trace event: nothing happens there. The jump
    /// to the next event, when the run goes on, is traced with the time it
    /// reaches, as it would be had the run not stopped, so a run stopped at
    /// deadlines has the same trace as one that was not.
    pub(super) fn stop_before(&self, deadline: Option<Duration>, next: Duration) -> bool {
        let Some(deadline) = deadline else {
            return false;
        };
        let now = self.elapsed();
        if now + next <= deadline {
            return false;
        }
        let to = self
            .time_limit
            .map_or(deadline, |limit| limit.min(deadline));
        if to > now {
            self.shared.clock.advance(to - now);
        }
        true
    }
}
