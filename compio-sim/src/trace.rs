use std::fmt;
use std::panic::Location;
use std::time::Duration;

use crate::buggify::Force;
use crate::divergence::DivergenceReport;
use crate::machine::Machine;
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
    fn process(self) -> Option<Process> {
        match self {
            Self::CoreStop { process, .. } | Self::CoreStart { process, .. } => Some(process),
            Self::Wake { process, .. } | Self::Poll { process, .. } => process,
            _ => None,
        }
    }
}

/// An event with the names of the process it is about; see
/// [`Trace::describe`].
struct Described<'a> {
    trace: &'a Trace,
    event: &'a Event,
}

impl fmt::Display for Described<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.event)?;
        match self.event.process().and_then(|p| self.trace.names_of(p)) {
            Some(names) => write!(f, " ({names})"),
            None => Ok(()),
        }
    }
}

impl fmt::Display for Trace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for event in &self.events {
            writeln!(f, "{}", self.describe(event))?;
        }
        Ok(())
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

/// The events of a simulation, in order, and the names of its machines and
/// processes.
///
/// Compare two traces with [`Trace::first_divergence`], or keep only the
/// [`Trace::digest`] of a run to compare against later. Its [`Display`]
/// shows one event a line, with the names of the processes they are about
/// (see [`Trace::describe`]).
///
/// [`Display`]: fmt::Display
#[derive(Debug, Clone, Default)]
pub struct Trace {
    events: Vec<Event>,
    hash: u64,
    // Who caused each event and where, for the divergence report: one per
    // event under the determinism check, otherwise empty.
    origins: Vec<Origin>,
    // Kept beside the events, outside the digest and equality: they come
    // from the code, not from the seed.
    machines: Vec<String>,
    processes: Vec<(String, Machine)>,
}

impl PartialEq for Trace {
    /// Two traces are equal when they hold the same events; where the
    /// events came from, and the names of machines and processes, are not
    /// compared.
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash && self.events == other.events
    }
}

impl Eq for Trace {}

impl Trace {
    pub(crate) fn name_machine(&mut self, machine: Machine, name: &str) {
        let index = machine.id() as usize;
        if self.machines.len() <= index {
            self.machines.resize(index + 1, String::new());
        }
        name.clone_into(&mut self.machines[index]);
    }

    pub(crate) fn name_process(&mut self, process: Process, name: &str, machine: Machine) {
        let index = process.id() as usize;
        if self.processes.len() <= index {
            self.processes.resize(index + 1, (String::new(), machine));
        }
        self.processes[index] = (name.to_owned(), machine);
    }

    /// The name of `machine` in this run, if it was added.
    #[must_use]
    pub fn machine_name(&self, machine: Machine) -> Option<&str> {
        self.machines.get(machine.id() as usize).map(String::as_str)
    }

    /// The name of `process` in this run, if it was spawned.
    #[must_use]
    pub fn process_name(&self, process: Process) -> Option<&str> {
        self.processes
            .get(process.id() as usize)
            .map(|(name, _)| name.as_str())
    }

    /// Shows `event` as its [`Display`](fmt::Display) does, followed by the
    /// names of the process it is about and its machine, such as
    /// `stop core 1 of process 0 ("server" on "db-1")`.
    #[must_use]
    pub fn describe<'a>(&'a self, event: &'a Event) -> impl fmt::Display + 'a {
        Described { trace: self, event }
    }

    /// The names of the processes that the events of `divergence` are about,
    /// for the report of a run that did not replay; empty if they have none.
    pub(crate) fn names_in(&self, divergence: &Divergence) -> String {
        let mut names = String::new();
        for event in [divergence.left, divergence.right].iter().flatten() {
            if let Some(process) = event.process()
                && let Some(name) = self.names_of(process)
                && !names.contains(&name)
            {
                names.push_str(if names.is_empty() { " (" } else { ", " });
                names.push_str(&format!("process {} is {name}", process.id()));
            }
        }
        if !names.is_empty() {
            names.push(')');
        }
        names
    }

    /// `"server" on "db-1"` for a process named `server` on the machine
    /// `db-1`.
    fn names_of(&self, process: Process) -> Option<String> {
        let (name, machine) = self.processes.get(process.id() as usize)?;
        Some(match self.machine_name(*machine) {
            Some(host) => format!("{name:?} on {host:?}"),
            None => format!("{name:?}"),
        })
    }

    /// Records `event` with where it came from, for the divergence report.
    pub(crate) fn push_with(&mut self, event: Event, origin: Origin) {
        // Origins line up with events only if every event has one.
        if self.origins.len() == self.events.len() {
            self.origins.push(origin);
        }
        self.push(event);
    }

    /// Where the event at `step` came from, if recorded.
    pub(crate) fn origin(&self, step: usize) -> Option<Origin> {
        (self.origins.len() == self.events.len())
            .then(|| self.origins.get(step).copied())
            .flatten()
    }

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
            Event::Wake {
                process,
                core,
                task,
            } => (9, mix(runtime_code(process, core)) ^ task),
            Event::Poll {
                process,
                core,
                task,
            } => (10, mix(runtime_code(process, core)) ^ task),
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

    /// Explains where `self` and `other` first differ: see
    /// [`DivergenceReport`]. Returns `None` if the traces are equal.
    #[must_use]
    pub fn divergence_report(&self, other: &Trace) -> Option<DivergenceReport> {
        DivergenceReport::new(self, other)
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

/// A runtime as one value: a process's core, or the runtime outside any
/// process.
fn runtime_code(process: Option<Process>, core: usize) -> u64 {
    match process {
        Some(process) => core_code(process, core),
        None => u64::MAX << 32 | core as u64,
    }
}

/// A runtime as reports name it.
pub(crate) struct RuntimeName(pub(crate) Option<Process>, pub(crate) usize);

impl fmt::Display for RuntimeName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(process) => write!(f, "process {}, core {}", process.id(), self.1),
            None => f.write_str("the root runtime"),
        }
    }
}

/// A task key as reports show it: the executor's slot, and the generation
/// of the slot when it was reused.
pub(crate) struct TaskName(pub(crate) u64);

impl fmt::Display for TaskName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // compio's keys hold the slot in the low half and a version, odd
        // while the slot is in use, in the high half.
        let (slot, version) = (self.0 & 0xffff_ffff, self.0 >> 32);
        if version <= 1 {
            write!(f, "{slot}")
        } else {
            write!(f, "{slot}#{}", version / 2 + 1)
        }
    }
}

/// What was running when an event was recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Actor {
    /// The run loop itself: timers firing, I/O completing, the choice of
    /// runtime.
    #[default]
    RunLoop,
    /// The future given to `Sim::block_on`.
    Root,
    /// A task, while it was polled.
    Task {
        process: Option<Process>,
        core: usize,
        task: u64,
    },
}

impl fmt::Display for Actor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RunLoop => f.write_str("the run loop"),
            Self::Root => f.write_str("the future passed to block_on"),
            Self::Task {
                process,
                core,
                task,
            } => write!(
                f,
                "task {} on {}",
                TaskName(*task),
                RuntimeName(*process, *core)
            ),
        }
    }
}

/// Where an event came from: what was running, and the call site that
/// made it, where known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Origin {
    pub(crate) actor: Actor,
    pub(crate) site: Option<&'static Location<'static>>,
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "in {}", self.actor)?;
        if let Some(site) = self.site {
            write!(f, ", at {site}")?;
        }
        Ok(())
    }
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

    #[test]
    fn a_divergence_names_the_processes_it_is_about() {
        let mut named = Trace::default();
        named.name_machine(Machine(0), "db-1");
        named.name_process(Process(0), "server", Machine(0));
        let stop = Event::CoreStop {
            process: Process(0),
            core: 1,
        };
        let start = Event::CoreStart {
            process: Process(0),
            core: 1,
        };
        let divergence = Divergence {
            step: 0,
            left: Some(stop),
            right: Some(start),
        };
        assert_eq!(
            named.names_in(&divergence),
            " (process 0 is \"server\" on \"db-1\")"
        );
        let unnamed = Divergence {
            step: 0,
            left: Some(Event::Entropy { len: 1 }),
            right: None,
        };
        assert_eq!(named.names_in(&unnamed), "");
        assert_eq!(Trace::default().names_in(&divergence), "");
        assert_eq!(
            named.describe(&stop).to_string(),
            "stop core 1 of process 0 (\"server\" on \"db-1\")"
        );
    }
}
