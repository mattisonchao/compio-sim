//! The trace a simulation records, as the rest of the crate reaches it.

use super::Shared;
use crate::machine::Machine;
use crate::process::Process;
use crate::trace::Trace;

impl Shared {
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
}
