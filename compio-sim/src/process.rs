//! Simulated processes: groups of tasks that crash and restart together.
//!
//! A process runs on a [`Machine`] and runs a `main` future, made by a
//! factory so that it can boot again after a crash. Every task it spawns, at
//! any depth, belongs to the process. [`kill`] drops all of them at once,
//! wherever they wait, as if the process had crashed; [`restart`] then boots a
//! fresh incarnation.
//!
//! ```
//! use std::time::Duration;
//!
//! use compio_sim::process;
//!
//! let mut sim = compio_sim::Builder::new().build().unwrap();
//! sim.block_on(async {
//!     let server = process::spawn("server", || async {
//!         compio::time::sleep(Duration::from_secs(3600)).await;
//!         unreachable!("killed before it wakes up");
//!     });
//!     compio::time::sleep(Duration::from_secs(1)).await;
//!     process::kill(server);
//!     assert!(!process::is_alive(server));
//! })
//! .unwrap();
//! ```
//!
//! A panic in a process fails the whole simulation, like a panic of the
//! future given to [`Sim::block_on`](crate::Sim::block_on).
//!
//! The functions panic when called outside a simulation.

use std::{any::Any, future::Future, rc::Rc};

use compio::runtime::{JoinError, Runtime, RuntimeBuilder, TaskTag};

use crate::{
    cluster::{self, Main},
    context,
    machine::{self, Machine},
};

/// A simulated process.
///
/// A handle that stays valid across crashes and restarts. Processes of one
/// simulation are numbered from 0 in the order they were spawned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Process(pub(crate) u32);

impl Process {
    /// The number of this process within its simulation.
    pub fn id(self) -> u32 {
        self.0
    }

    /// The machine the process runs on.
    ///
    /// # Panics
    ///
    /// Panics when called outside the simulation of the process.
    pub fn machine(self) -> Machine {
        context::with(|shared| shared.cluster.borrow().process(self).machine)
    }
}

/// Starts a process that runs `main` on a machine of its own, and returns its
/// handle.
///
/// The machine is added to the first datacenter (created if there is none)
/// and named like the process. Use [`spawn_on`] to share a machine.
///
/// `main` is called now, and again by every [`restart`].
pub fn spawn<F, Fut>(name: impl Into<String>, main: F) -> Process
where
    F: Fn() -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
{
    let name = name.into();
    let datacenter = context::with(|shared| shared.cluster.borrow_mut().default_datacenter());
    let machine = machine::add(name.clone(), datacenter);
    spawn_on(machine, name, main)
}

/// Starts a process that runs `main` on `machine`, and returns its handle.
///
/// If the machine is down, the process boots with it on the next
/// [`machine::reboot`].
///
/// `main` is called now, and again at every boot.
pub fn spawn_on<F, Fut>(machine: Machine, name: impl Into<String>, main: F) -> Process
where
    F: Fn() -> Fut + 'static,
    Fut: Future<Output = ()> + 'static,
{
    let main: Main = Rc::new(move || Box::pin(main()));
    let (process, up) = context::with(|shared| {
        let mut cluster = shared.cluster.borrow_mut();
        let process = cluster.add_process(name.into(), machine, main);
        (process, cluster.machine(machine).up)
    });
    if up {
        boot(process);
    }
    process
}

/// Crashes `process`: drops every task it has, and keeps it down until
/// [`restart`]. Does nothing if it is already down.
///
/// The tasks are dropped before any other task runs, including the calling
/// task if it belongs to `process`. Whoever awaits one of them gets
/// [`JoinError::Cancelled`].
pub fn kill(process: Process) {
    let killed = context::with(|shared| {
        let mut cluster = shared.cluster.borrow_mut();
        let state = cluster.process_mut(process);
        if !state.alive {
            return None;
        }
        state.alive = false;
        let runtime = state.runtime.clone().expect("a live process has a runtime");
        Some((runtime, cluster::tag(process, state.incarnation)))
    });
    if let Some((runtime, tag)) = killed {
        runtime.cancel_tagged(tag);
        // Its process-local state dies with it.
        #[cfg(compio_sim)]
        context::with(|shared| shared.buggify.drop_locals(tag));
        // Its sockets and files close as the OS closes them.
        #[cfg(compio_sim)]
        context::with(|shared| shared.world().with_state(|st| st.close_owned_by(process)));
    }
}

/// Crashes `process` if it is up, then boots it again from its `main`.
///
/// If its machine is down, the process stays down until the machine reboots.
pub fn restart(process: Process) {
    kill(process);
    let up = context::with(|shared| {
        let cluster = shared.cluster.borrow();
        cluster.machine(cluster.process(process).machine).up
    });
    if up {
        boot(process);
    }
}

/// Whether `process` is up: booted and not killed since.
///
/// A process whose `main` returned is still up, with whatever tasks it left
/// running.
pub fn is_alive(process: Process) -> bool {
    context::with(|shared| shared.cluster.borrow().process(process).alive)
}

/// The process the calling task belongs to, or `None` outside any process.
pub fn current() -> Option<Process> {
    context::with(|_| ());
    cluster::process_of(Runtime::with_current(|rt| rt.current_tag()))
}

/// Boots a new incarnation of a process that is down.
pub(crate) fn boot(process: Process) {
    let (tag, main, runtime) = context::with(|shared| {
        let runtime = runtime_of(shared, process);
        let mut cluster = shared.cluster.borrow_mut();
        let state = cluster.process_mut(process);
        debug_assert!(!state.alive);
        state.incarnation += 1;
        assert!(
            cluster::incarnation_fits(state.incarnation),
            "process restarted too often"
        );
        state.alive = true;
        (
            cluster::tag(process, state.incarnation),
            state.main.clone(),
            runtime,
        )
    });

    context::with(|shared| {
        shared.as_active(Some(process), || {
            runtime.enter(|| boot_on(&runtime, tag, main))
        })
    });
}

fn boot_on(rt: &Runtime, tag: TaskTag, main: Main) {
    let task = rt.with_tag(tag, || compio::runtime::spawn(main()));
    // The watcher belongs to no process, so that it outlives a crash.
    rt.with_tag(TaskTag::NONE, || {
        compio::runtime::spawn(async move {
            if let Err(JoinError::Panicked(payload)) = task.await {
                context::with(|shared| shared.fail(payload));
            }
        })
    })
    .detach();
}

/// The runtime of `process`, built at its first boot.
fn runtime_of(shared: &crate::context::Shared, process: Process) -> Runtime {
    if let Some(runtime) = &shared.cluster.borrow().process(process).runtime {
        return runtime.clone();
    }
    let mut builder = RuntimeBuilder::new();
    // One poll per tick, so that the run loop can interleave processes at
    // every await.
    builder.clock(shared.clock.clone()).max_polls_per_tick(1);
    if let Some(factory) = shared.scheduling.factory() {
        builder.scheduler(factory);
    }
    let runtime = builder
        .build()
        .expect("compio-sim: cannot build the runtime of a process");
    shared.cluster.borrow_mut().process_mut(process).runtime = Some(runtime.clone());
    runtime
}

/// The first panic of a process, kept for the simulation to resume.
pub(crate) type Panic = Box<dyn Any + Send>;
