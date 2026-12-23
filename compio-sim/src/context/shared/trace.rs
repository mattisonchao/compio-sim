//! The trace a simulation records, as the rest of the crate reaches it.

use super::Shared;
use crate::machine::Machine;
use crate::process::Process;
use crate::trace::Trace;

impl Shared {
    /// Keeps only the newest events of the trace, and its digest of them
    /// all, from now on: see [`Trace::bounded`]. Called before the
    /// simulation records anything.
    pub(crate) fn bound_trace(&self) {
        *self.trace.borrow_mut() = Trace::bounded();
    }

    /// Lets the trace show `machine` by its name.
    pub(crate) fn name_machine(&self, machine: Machine, name: &str) {
        self.trace.borrow_mut().name_machine(machine, name);
    }

    /// Lets the trace show `process`, on `machine`, by its name.
    pub(crate) fn name_process(&self, process: Process, name: &str, machine: Machine) {
        self.trace.borrow_mut().name_process(process, name, machine);
    }

    pub(crate) fn trace(&self) -> Trace {
        self.trace.borrow().clone()
    }

    /// The trace, taken out of the simulation without a copy, for a caller
    /// that is done with it: the runner, once a seed has run.
    pub(crate) fn take_trace(&self) -> Trace {
        std::mem::take(&mut self.trace.borrow_mut())
    }

    /// Makes room in the trace for `events` events and `origins` origins
    /// before the simulation records anything, so it is allocated once
    /// instead of growing; see `Builder::reserve_trace`.
    pub(crate) fn reserve_trace(&self, events: usize, origins: usize) {
        self.trace.borrow_mut().reserve(events, origins);
    }
}
