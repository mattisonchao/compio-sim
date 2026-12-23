//! The errors a simulation can end with.

use std::time::Duration;

use crate::escape::Escape;
#[cfg(doc)]
use crate::sim::Builder;

/// Why a simulation could not finish.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
#[must_use]
pub enum Error {
    /// The future was pending, no task could run, no timer was pending and no
    /// real I/O finished within the grace period.
    #[error(
        "deadlock at virtual time {elapsed:?}: the future is pending, no task can run and no \
         timer is pending\nlook for a wait that nothing ends: a channel no task sends on, a net::hold or \
         partition never released, a barrier never resumed"
    )]
    Deadlock {
        /// Virtual time elapsed when the deadlock was found.
        elapsed: Duration,
    },
    /// Virtual time would have passed the configured limit.
    #[error(
        "seed {seed}: virtual time would pass the limit of {limit:?}; raise it with \
         Builder::time_limit, or turn it off with Builder::time_limit(None)"
    )]
    TimeLimit {
        /// The seed of the simulation.
        seed: u64,
        /// The configured limit.
        limit: Duration,
    },
    /// The run made no progress: tasks kept waking each other without
    /// virtual time moving, or code busy-waited on the clock; see `cause`.
    #[error("livelock at virtual time {elapsed:?}: {steps} {cause}\n{}", .cause.next_step())]
    Livelock {
        /// The limit that was reached: scheduler steps without time moving
        /// ([`Builder::livelock_limit`]), or clock reads in one step
        /// ([`ClockSpin`](crate::time::ClockSpin)).
        steps: u64,
        /// Virtual time elapsed when the livelock was found.
        elapsed: Duration,
        /// What made no progress.
        cause: LivelockCause,
    },
    /// Code inside the simulation reached the real machine around compio.
    /// See [`escape`](crate::escape).
    #[error("{0}")]
    Escape(Box<Escape>),
    /// A `buggify!` failpoint was forced but no site reached it by the end
    /// of the run; see [`buggify`](mod@crate::buggify).
    #[error(
        "forced site {} never reached\nforce only failpoints the run reaches (a site built against \
         another compio-sim-buggify version is never seen), or allow it with \
         compio_sim::buggify::allow_unreached",
        quoted(names)
    )]
    ForcedUnreached {
        /// The names forced and never reached, in order.
        names: Vec<String>,
    },
    /// The thread took its `std` hash-map keys from the OS before the
    /// simulation was built, so hash maps iterate in an order the seed does
    /// not decide. Returned under the
    /// [determinism check](Builder::check_determinism). Keys that an earlier
    /// simulation on the thread made from its seed are not stale: they only
    /// warn, since the simulations on the thread replay together;
    /// see [Hash maps and determinism](crate#hash-maps-and-determinism).
    #[error(
        "this thread made its hash-map keys (std's RandomState) before the simulation was \
         built, so hash maps iterate in an order the seed does not decide and two runs of the \
         seed can differ; build each simulation on a fresh thread \
         (compio_sim::on_fresh_thread, as the runner does), or give maps that are iterated on \
         a wake path a fixed hasher (std::hash::BuildHasherDefault)"
    )]
    StaleHashKeys,
}

/// `names`, each quoted, separated by commas.
fn quoted(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|name| format!("{name:?}")).collect();
    quoted.join(", ")
}

/// What an [`Error::Livelock`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum LivelockCause {
    /// Tasks kept waking each other without waiting for time or I/O.
    #[error("steps without time moving")]
    Steps,
    /// Code read the clock over and over in one scheduler step: a busy-wait
    /// on the clock that never yields. See [`Builder::clock_spin`].
    #[error("clock reads in one scheduler step: code busy-waits on the clock")]
    ClockSpin,
}

impl LivelockCause {
    /// What to do about it, for the error's message.
    fn next_step(self) -> &'static str {
        match self {
            Self::Steps => {
                "tasks keep waking each other without waiting on time or I/O: find the loop, or \
                 raise Builder::livelock_limit"
            }
            Self::ClockSpin => "make the loop wait or yield, or tune Builder::clock_spin",
        }
    }
}
