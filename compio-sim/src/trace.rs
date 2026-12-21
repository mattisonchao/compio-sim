use std::fmt;
use std::time::Duration;

use crate::buggify::Force;
use crate::process::Process;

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

/// The events of a simulation, in order.
///
/// Compare two traces with [`Trace::first_divergence`], or keep only the
/// [`Trace::digest`] of a run to compare against later.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Trace {
    events: Vec<Event>,
    hash: u64,
}

impl Trace {
    pub(crate) fn push(&mut self, event: Event) {
        let (tag, value) = match event {
            Event::Advance { to } => (1, u64::try_from(to.as_nanos()).unwrap_or(u64::MAX)),
            Event::Random { stream, value } => (2 | ((stream.index() as u64 + 1) << 8), value),
            Event::Entropy { len } => (3, len),
            Event::BuggifySite {
                name,
                file,
                line,
                column,
                enabled,
            } => (4, site_hash(name, file, line, column) ^ u64::from(enabled)),
            Event::Buggify {
                name,
                file,
                line,
                column,
                fired,
            } => (5, site_hash(name, file, line, column) ^ u64::from(fired)),
            Event::BuggifyForce { name, force } => (6, str_hash(name) ^ mix(force.code())),
            Event::CoreStop { process, core } => (7, core_code(process, core)),
            Event::CoreStart { process, core } => (8, core_code(process, core)),
        };
        self.hash = mix(mix(self.hash ^ tag) ^ value);
        self.events.push(event);
    }

    /// The recorded events, oldest first.
    #[must_use]
    pub fn events(&self) -> &[Event] {
        &self.events
    }

    /// The number of recorded events.
    #[must_use]
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Whether no event was recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// A hash of every event in order: the value two runs of one seed must
    /// agree on.
    ///
    /// It is stable across platforms and releases of the same compio-sim
    /// minor version, so it can be stored and compared later.
    #[must_use]
    pub fn digest(&self) -> u64 {
        self.hash
    }

    /// Finds the first event where `self` and `other` differ.
    ///
    /// Returns `None` if the traces are equal.
    #[must_use]
    pub fn first_divergence(&self, other: &Trace) -> Option<Divergence> {
        let len = self.events.len().max(other.events.len());
        (0..len).find_map(|step| {
            let left = self.events.get(step).copied();
            let right = other.events.get(step).copied();
            (left != right).then_some(Divergence { step, left, right })
        })
    }
}

/// Where two [`Trace`]s first differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Divergence {
    /// The index of the first differing event.
    pub step: usize,
    /// The event of the first trace at `step`, or `None` if it ended there.
    pub left: Option<Event>,
    /// The event of the second trace at `step`, or `None` if it ended there.
    pub right: Option<Event>,
}

impl fmt::Display for Divergence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let show = |event: &Option<Event>| match event {
            Some(event) => event.to_string(),
            None => "end of trace".to_owned(),
        };
        write!(
            f,
            "at step {}: first run: {}; second run: {}",
            self.step,
            show(&self.left),
            show(&self.right)
        )
    }
}

/// A hash of a source location, the same on every platform.
/// Its failpoint's name counts too; an unnamed site hashes as it always did.
fn site_hash(name: Option<&str>, file: &str, line: u32, column: u32) -> u64 {
    let at = mix(str_hash(file) ^ (u64::from(line) << 32 | u64::from(column))) << 1;
    match name {
        Some(name) => at ^ (str_hash(name) << 1),
        None => at,
    }
}

/// A process and one of its cores as one value, the same on every platform.
fn core_code(process: Process, core: usize) -> u64 {
    u64::from(process.id()) << 32 | core as u64
}

/// A hash of a string, the same on every platform.
fn str_hash(s: &str) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in s.bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// A 64-bit finalizer that spreads every input bit over the output.
fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 33)).wrapping_mul(0xff51_afd7_ed55_8ccd);
    z = (z ^ (z >> 33)).wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    z ^ (z >> 33)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trace(events: &[Event]) -> Trace {
        let mut trace = Trace::default();
        for event in events {
            trace.push(*event);
        }
        trace
    }

    #[test]
    fn hash_depends_on_order_and_kind() {
        let a = Event::Random {
            stream: Stream::User,
            value: 1,
        };
        let b = Event::Random {
            stream: Stream::User,
            value: 2,
        };
        let t = Event::Advance {
            to: Duration::from_nanos(1),
        };
        assert_eq!(trace(&[a, b]).digest(), trace(&[a, b]).digest());
        assert_ne!(trace(&[a, b]).digest(), trace(&[b, a]).digest());
        assert_ne!(trace(&[a]).digest(), trace(&[t]).digest());
        assert_ne!(trace(&[]).digest(), trace(&[a]).digest());
    }

    #[test]
    fn a_name_changes_the_hash_of_a_site() {
        let site = |name| Event::Buggify {
            name,
            file: "src/wal.rs",
            line: 3,
            column: 9,
            fired: true,
        };
        assert_ne!(
            trace(&[site(None)]).digest(),
            trace(&[site(Some("wal-read"))]).digest()
        );
        assert_ne!(
            trace(&[site(Some("a"))]).digest(),
            trace(&[site(Some("b"))]).digest()
        );
        assert_eq!(site(None).to_string(), "buggify at src/wal.rs:3:9 fired");
        assert_eq!(
            site(Some("wal-read")).to_string(),
            "buggify at \"wal-read\" (src/wal.rs:3:9) fired"
        );
    }

    #[test]
    fn divergence_finds_first_difference() {
        let a = Event::Random {
            stream: Stream::User,
            value: 1,
        };
        let b = Event::Random {
            stream: Stream::User,
            value: 2,
        };
        assert_eq!(trace(&[a, b]).first_divergence(&trace(&[a, b])), None);
        assert_eq!(
            trace(&[a, a]).first_divergence(&trace(&[a, b])),
            Some(Divergence {
                step: 1,
                left: Some(a),
                right: Some(b)
            })
        );
        assert_eq!(
            trace(&[a]).first_divergence(&trace(&[a, b])),
            Some(Divergence {
                step: 1,
                left: None,
                right: Some(b)
            })
        );
    }
}
