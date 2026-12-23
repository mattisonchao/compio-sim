mod event;
mod hash;
mod origin;

use std::fmt;

use crate::divergence::DivergenceReport;
use crate::machine::Machine;
use crate::process::Process;

use self::hash::{core_code, mix, runtime_code, site_hash, str_hash};

pub use self::event::{Event, Stream};
pub(crate) use self::origin::{Actor, Origin, RuntimeName, TaskName};

/// The fewest newest events a [bounded](Trace::bounded) trace holds: more
/// than the report of a stuck run shows.
pub(crate) const BOUNDED_EVENTS: usize = 64;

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
    // Bounded: only the newest events are kept, at least this many; the
    // digest still covers them all.
    keep: Option<usize>,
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
    /// A trace that keeps the digest of every event but holds only the
    /// newest [`BOUNDED_EVENTS`] at least, and no origins: for a run whose
    /// events nothing will read but the report of a stuck run, which shows
    /// the last few.
    pub(crate) fn bounded() -> Self {
        Self {
            keep: Some(BOUNDED_EVENTS),
            ..Self::default()
        }
    }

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
        // Origins line up with events only if every event has one; a
        // bounded trace keeps none.
        if self.keep.is_none() && self.origins.len() == self.events.len() {
            self.origins.push(origin);
        }
        self.push(event);
    }

    /// Makes room for `events` events and `origins` origins, so a trace of
    /// about that length is allocated once.
    pub(crate) fn reserve(&mut self, events: usize, origins: usize) {
        self.events.reserve_exact(events);
        self.origins.reserve_exact(origins);
    }

    /// The number of origins recorded: one per event under the determinism
    /// check, otherwise none.
    pub(crate) fn origins_len(&self) -> usize {
        self.origins.len()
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
        // Drop the older half at twice the bound: the newest stay in one
        // slice, at a cost of one move per event.
        if let Some(keep) = self.keep
            && self.events.len() >= 2 * keep
        {
            self.events.drain(..self.events.len() - keep);
        }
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

#[cfg(test)]
mod tests;
