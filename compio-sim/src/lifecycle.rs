//! Callbacks on crashes, boots and disk wipes.
//!
//! Code that keeps its own fakes next to the simulation, such as an in-memory
//! metadata store, registers a callback with [`on_event`] to lose state the
//! same way a process or machine does.
//!
//! ```
//! use std::{cell::RefCell, rc::Rc};
//!
//! use compio_sim::{
//!     lifecycle::{self, LifecycleEvent},
//!     process,
//! };
//!
//! let mut sim = compio_sim::Builder::new().build().unwrap();
//! sim.block_on(async {
//!     let seen = Rc::new(RefCell::new(Vec::new()));
//!     let s = seen.clone();
//!     lifecycle::on_event(move |event| s.borrow_mut().push(*event));
//!
//!     let p = process::spawn("server", || std::future::pending());
//!     process::restart(p);
//!     assert_eq!(*seen.borrow(), [
//!         LifecycleEvent::ProcessBoot(p),
//!         LifecycleEvent::ProcessKill(p),
//!         LifecycleEvent::ProcessBoot(p),
//!     ]);
//! })
//! .unwrap();
//! ```
//!
//! The functions panic when called outside a simulation.

use std::rc::Rc;

use compio::runtime::TaskTag;

use crate::context;
use crate::machine::Machine;
use crate::process::Process;

/// Something that happened to a process or machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LifecycleEvent {
    /// The process was killed, on its own or with its machine. Its tasks are
    /// dropped before any other task runs.
    ProcessKill(Process),
    /// A new incarnation of the process booted. Its `main` is spawned but has
    /// not run yet.
    ProcessBoot(Process),
    /// The machine lost power. The kills of its processes follow.
    PowerLoss(Machine),
    /// The machine booted. The boots of its processes follow.
    MachineBoot(Machine),
    /// The machine's disk was replaced by an empty one.
    DiskWipe(Machine),
}

type Callback = Rc<dyn Fn(&LifecycleEvent)>;

/// The registered callbacks, in order.
#[derive(Default, Clone)]
pub(crate) struct Callbacks(Vec<Callback>);

impl std::fmt::Debug for Callbacks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} callbacks", self.0.len())
    }
}

/// Calls `f` on every lifecycle event from now on, after the callbacks
/// registered before it.
///
/// `f` runs at the moment of the event, outside any process: tasks it spawns
/// belong to no process, and its I/O to no machine. For a process kill or
/// boot, `process_local!` values read in `f` are the ones of that
/// incarnation; a kill drops them after the callbacks.
pub fn on_event(f: impl Fn(&LifecycleEvent) + 'static) {
    context::with(|shared| shared.callbacks.borrow_mut().0.push(Rc::new(f)));
}

/// Calls the callbacks with `event`.
pub(crate) fn emit(event: LifecycleEvent) {
    emit_about(event, None);
}

/// Calls the callbacks with `event`, about the incarnation `tag`: while they
/// run, `process_local!` values are the ones of that incarnation.
pub(crate) fn emit_about(event: LifecycleEvent, tag: Option<TaskTag>) {
    context::with(|shared| {
        let callbacks = shared.callbacks.borrow().clone();
        if callbacks.0.is_empty() {
            return;
        }
        shared.outside_processes(|| {
            shared.with_locals_of(tag, || {
                for callback in &callbacks.0 {
                    callback(&event);
                }
            })
        });
    });
}
