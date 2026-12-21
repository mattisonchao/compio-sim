//! [`WorkloadCx`]: what a workload can reach of the run.

use std::fmt;
use std::rc::Rc;
use std::time::Duration;

use super::Run;
use crate::machine::{Datacenter, Machine};
use crate::process::Process;
use crate::workload::{Drawn, Phase};

/// What a workload can reach of the run: the cluster, the knobs, the phase.
pub struct WorkloadCx {
    pub(super) run: Rc<Run>,
}

impl fmt::Debug for WorkloadCx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkloadCx")
            .field("drawn", &self.run.drawn)
            .field("phase", &self.run.phase.get())
            .finish_non_exhaustive()
    }
}

impl WorkloadCx {
    /// The configuration this seed drew.
    #[must_use]
    pub fn drawn(&self) -> &Drawn {
        &self.run.drawn
    }

    /// The value drawn for the knob `name`, or `None` if the spec did not
    /// declare it.
    #[must_use]
    pub fn knob(&self, name: &str) -> Option<u64> {
        self.run.drawn.knobs.get(name).copied()
    }

    /// The classes of the cluster, in the order the spec added them.
    #[must_use]
    pub fn classes(&self) -> Vec<String> {
        self.run
            .drawn
            .classes
            .iter()
            .map(|(c, _)| c.clone())
            .collect()
    }

    /// The processes of `class`, by index.
    #[must_use]
    pub fn processes(&self, class: &str) -> Vec<Process> {
        self.members()
            .filter(|(c, _, _)| &**c == class)
            .map(|(_, p, _)| p)
            .collect()
    }

    /// The machines of the processes of `class`, by index.
    #[must_use]
    pub fn machines(&self, class: &str) -> Vec<Machine> {
        self.members()
            .filter(|(c, _, _)| &**c == class)
            .map(|(_, _, m)| m)
            .collect()
    }

    /// Every process of the cluster.
    #[must_use]
    pub fn all_processes(&self) -> Vec<Process> {
        self.members().map(|(_, p, _)| p).collect()
    }

    /// Every machine of the cluster.
    #[must_use]
    pub fn all_machines(&self) -> Vec<Machine> {
        self.members().map(|(_, _, m)| m).collect()
    }

    /// The class of `process`, if it belongs to the cluster.
    #[must_use]
    pub fn class_of(&self, process: Process) -> Option<String> {
        self.members()
            .find(|(_, p, _)| *p == process)
            .map(|(c, _, _)| c.to_string())
    }

    /// The datacenters of the cluster.
    #[must_use]
    pub fn datacenters(&self) -> &[Datacenter] {
        &self.run.datacenters
    }

    /// The phase the run is in.
    #[must_use]
    pub fn phase(&self) -> Phase {
        self.run.phase.get()
    }

    /// Whether fault workloads are injecting faults: the start phase.
    #[must_use]
    pub fn is_injecting_faults(&self) -> bool {
        self.phase() == Phase::Start
    }

    /// Whether the start phase is on and its duration not over yet.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.phase() == Phase::Start && crate::time::elapsed() < self.run.start_ends.get()
    }

    /// The most the start phase lasts.
    #[must_use]
    pub fn duration(&self) -> Duration {
        self.run.duration
    }

    fn members(&self) -> impl Iterator<Item = (Rc<str>, Process, Machine)> + '_ {
        self.run.members.iter().cloned()
    }
}
