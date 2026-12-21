//! The events a trace records, and the random streams they draw from.

use std::fmt;
use std::time::Duration;

use crate::buggify::Force;
use crate::process::Process;

use super::{RuntimeName, TaskName};

/// One nondeterministic choice the simulation made.
///
/// Two runs of the same seed must produce the same events in the same order;
/// the first place they differ is where determinism was lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Event {
    /// Nothing could run, so virtual time jumped to the next timer.
    ///
    /// `to` is the virtual time elapsed since the simulation started.
    Advance {
        /// The new virtual time.
        to: Duration,
    },
    /// A random value was drawn from one of the simulation's streams.
    Random {
        /// The stream it came from.
        stream: Stream,
        /// The raw 64-bit draw.
        value: u64,
    },
    /// Code asked the operating system for random bytes (`getrandom`,
    /// `getentropy`), for example to seed a hash map or a TLS library, and got
    /// them from the simulation's entropy stream instead.
    Entropy {
        /// How many bytes were handed out.
        len: u64,
    },
    /// A `buggify!` site (or the first site of a named failpoint) was reached
    /// for the first time, and was enabled or not for this seed.
    BuggifySite {
        /// The name of its failpoint, if it has one.
        name: Option<&'static str>,
        /// The file of the site.
        file: &'static str,
        /// Its line.
        line: u32,
        /// Its column.
        column: u32,
        /// Whether it may fire in this run.
        enabled: bool,
    },
    /// An enabled or forced `buggify!` site was reached, and fired or not.
    Buggify {
        /// The name of its failpoint, if it has one.
        name: Option<&'static str>,
        /// The file of the site.
        file: &'static str,
        /// Its line.
        line: u32,
        /// Its column.
        column: u32,
        /// Whether it fired.
        fired: bool,
    },
    /// A test forced the named failpoint `name`; see
    /// [`buggify`](mod@crate::buggify).
    BuggifyForce {
        /// The name of the failpoint.
        name: &'static str,
        /// How it was forced.
        force: Force,
    },
    /// A core of a running process stopped: its tasks were dropped and its
    /// sockets closed. See [`Process::stop_core`].
    CoreStop {
        /// The process.
        process: Process,
        /// The core.
        core: usize,
    },
    /// A stopped core of a running process started again, empty. See
    /// [`Process::start_core`].
    CoreStart {
        /// The process.
        process: Process,
        /// The core.
        core: usize,
    },
    /// A task became runnable: it was spawned, or woken while not queued.
    /// Recorded only under the
    /// [determinism check](crate::Builder::check_determinism), with
    /// [`Scheduling::Random`](crate::Scheduling::Random) or
    /// [`Scheduling::Pct`](crate::Scheduling::Pct).
    Wake {
        /// The process whose runtime runs the task, or `None` for the
        /// runtime outside any process.
        process: Option<Process>,
        /// The core of that process (0 outside any process).
        core: usize,
        /// The task's key in that runtime.
        task: u64,
    },
    /// The scheduler picked a runnable task to poll. Recorded only under
    /// the determinism check, as [`Event::Wake`] is.
    Poll {
        /// The process whose runtime runs the task, or `None` for the
        /// runtime outside any process.
        process: Option<Process>,
        /// The core of that process (0 outside any process).
        core: usize,
        /// The task's key in that runtime.
        task: u64,
    },
}

/// A named stream of random values.
///
/// Each subsystem draws from its own stream, derived from the seed, so that
/// draws added in one do not shift the values another sees: a test that
/// draws one more number with [`rand`](crate::rand) keeps the same network
/// latencies and task order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Stream {
    /// [`rand`](crate::rand), for the code under test.
    User,
    /// The order of tasks and runtimes.
    Sched,
    /// Network latencies and losses.
    Net,
    /// Disk latencies and what a power loss keeps.
    Disk,
    /// The faults that fault workloads inject.
    Faults,
    /// The configuration a test spec draws per seed.
    Config,
}

impl Stream {
    pub(crate) const ALL: [Self; 6] = [
        Self::User,
        Self::Sched,
        Self::Net,
        Self::Disk,
        Self::Faults,
        Self::Config,
    ];

    pub(crate) fn index(self) -> usize {
        self as usize
    }

    /// Mixed into the seed. `User` keeps the seed itself, so that its values
    /// stay as they were before streams were split.
    pub(crate) fn salt(self) -> u64 {
        match self {
            Self::User => 0,
            Self::Sched => 0x7363_6865_645f_7631,
            Self::Net => 0x6e65_745f_5f5f_7631,
            Self::Disk => 0x6469_736b_5f5f_7631,
            Self::Faults => 0x6661_756c_7473_7631,
            Self::Config => 0x636f_6e66_6967_7631,
        }
    }
}

impl fmt::Display for Stream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::User => "user",
            Self::Sched => "sched",
            Self::Net => "net",
            Self::Disk => "disk",
            Self::Faults => "faults",
            Self::Config => "config",
        })
    }
}

impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Advance { to } => write!(f, "advance time to {to:?}"),
            Self::Random { stream, value } => {
                write!(f, "draw {stream} random value {value:#018x}")
            }
            Self::Entropy { len } => write!(f, "hand out {len} bytes of entropy"),
            Self::BuggifySite {
                name,
                file,
                line,
                column,
                enabled,
            } => {
                let state = if *enabled { "enabled" } else { "disabled" };
                let site = SiteName(*name, file, *line, *column);
                write!(f, "buggify site {site} {state}")
            }
            Self::Buggify {
                name,
                file,
                line,
                column,
                fired,
            } => {
                let state = if *fired { "fired" } else { "did not fire" };
                let site = SiteName(*name, file, *line, *column);
                write!(f, "buggify at {site} {state}")
            }
            Self::BuggifyForce {
                name,
                force: Force::Unforced,
            } => write!(f, "buggify failpoint {name:?} unforced"),
            Self::BuggifyForce { name, force } => {
                write!(f, "buggify failpoint {name:?} forced to {force}")
            }
            Self::CoreStop { process, core } => {
                write!(f, "stop core {core} of process {}", process.id())
            }
            Self::CoreStart { process, core } => {
                write!(f, "start core {core} of process {}", process.id())
            }
            Self::Wake {
                process,
                core,
                task,
            } => write!(
                f,
                "wake task {} on {}",
                TaskName(*task),
                RuntimeName(*process, *core)
            ),
            Self::Poll {
                process,
                core,
                task,
            } => write!(
                f,
                "poll task {} on {}",
                TaskName(*task),
                RuntimeName(*process, *core)
            ),
        }
    }
}

impl Event {
    /// The process the event is about, if any.
    pub(super) fn process(self) -> Option<Process> {
        match self {
            Self::CoreStop { process, .. } | Self::CoreStart { process, .. } => Some(process),
            Self::Wake { process, .. } | Self::Poll { process, .. } => process,
            _ => None,
        }
    }
}

/// A `buggify!` site as the trace shows it: its failpoint's name, or else
/// where it is.
struct SiteName<'a>(Option<&'static str>, &'a str, u32, u32);

impl fmt::Display for SiteName<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self(name, file, line, column) = self;
        match name {
            Some(name) => write!(f, "{name:?} ({file}:{line}:{column})"),
            None => write!(f, "{file}:{line}:{column}"),
        }
    }
}
