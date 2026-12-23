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
//! # Cores
//!
//! A process has one or more cores, set with [`Builder::cores`]. Each core
//! is a compio runtime of its own, as in a thread-per-core program: `main`
//! runs on core 0, [`spawn_on_core`] starts work on another, and
//! [`core_index`] tells a task where it runs. Wakers and
//! channels work across cores, and a kill ends all of them together.
//! [`Process::stop_core`] ends one core while the others keep running.
//!
//! A panic in a process fails the whole simulation, like a panic of the
//! future given to [`Sim::block_on`](crate::Sim::block_on). So does a panic
//! in any task, of a process or of the test body, whose result nobody reads:
//! a detached task, or one whose `JoinHandle` is dropped unread. A panic the
//! program reads by awaiting the `JoinHandle` is the program's to handle.
//!
//! The functions panic when called outside a simulation.

use std::any::Any;
use std::panic::Location;

use compio::runtime::{PanicHandler, Runtime, RuntimeBuilder, TaskTag};

use crate::cluster::{self, Main};
use crate::context::{self, Shared};
use crate::lifecycle::{self, LifecycleEvent};
use crate::machine::Machine;
use crate::trace::Event;

mod cores;
mod spawn;

use self::cores::check_core;
pub use self::cores::{SpawnError, core_index, spawn_on_core, try_spawn_on_core};
pub use self::spawn::{Builder, by_name, spawn, spawn_on};

/// A simulated process.
///
/// A handle that stays valid across crashes and restarts. Processes of one
/// simulation are numbered from 0 in the order they were spawned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Process(pub(crate) u32);

impl Process {
    /// The number of this process within its simulation.
    #[must_use]
    pub fn id(self) -> u32 {
        self.0
    }

    /// The name of the process, given to its [`Builder`], or
    /// `process-<number>` when that was empty.
    ///
    /// # Panics
    ///
    /// Panics when called outside the simulation of the process.
    #[must_use]
    pub fn name(self) -> String {
        context::with(|shared| shared.cluster.borrow().process(self).name.clone())
    }

    /// The machine the process runs on.
    ///
    /// # Panics
    ///
    /// Panics when called outside the simulation of the process.
    #[must_use]
    pub fn machine(self) -> Machine {
        context::with(|shared| shared.cluster.borrow().process(self).machine)
    }

    /// The number of cores of the process.
    ///
    /// # Panics
    ///
    /// Panics when called outside the simulation of the process.
    #[must_use]
    pub fn cores(self) -> usize {
        context::with(|shared| shared.cluster.borrow().process(self).cores)
    }

    /// Stops core `core` of the process while its other cores keep running,
    /// as when one thread of a thread-per-core server dies.
    ///
    /// Every task of the process on that core is dropped before any other
    /// task runs, including the calling task if it runs there; whoever awaits
    /// one of them gets
    /// [`JoinError::Cancelled`](compio::runtime::JoinError::Cancelled). With
    /// `--cfg compio_sim`, the sockets the core holds close as if their
    /// process had died, so peers
    /// see EOF or a reset: those it opened or accepted, and those handed over
    /// to it and used there. Its listeners leave their `SO_REUSEPORT` groups,
    /// whose new connections go to the other cores. Its
    /// [`core_local!`](crate::core_local) values are dropped, as a dead
    /// thread's thread-locals are.
    ///
    /// The core stays stopped, and [`try_spawn_on_core`] onto it fails, until
    /// [`start_core`](Self::start_core) or the next boot of the process. The
    /// stop is recorded in the trace as [`Event::CoreStop`](crate::Event).
    /// Does nothing if the process is down or the core already stopped.
    /// A workload's quiescence restarts processes that are down, not stopped
    /// cores: a fault that stops a core starts it again itself.
    ///
    /// # Panics
    ///
    /// Panics when called outside the simulation of the process, or if the
    /// process has no core `core`.
    pub fn stop_core(self, core: usize) {
        let stopped = context::with(|shared| {
            let stopped = {
                let mut cluster = shared.cluster.borrow_mut();
                let state = cluster.process_mut(self);
                check_core(self, state.cores, core);
                if !state.alive || !state.stopped_cores.insert(core) {
                    return None;
                }
                Some((
                    state.runtimes[core].clone(),
                    cluster::tag(self, state.incarnation),
                ))
            };
            shared.record(Event::CoreStop {
                process: self,
                core,
            });
            stopped
        });
        if let Some((runtime, tag)) = stopped {
            runtime.cancel_tagged(tag);
            #[cfg(compio_sim)]
            context::with(|shared| {
                shared
                    .world()
                    .with_state(|st| st.close_sockets_of_core(self, core));
                // Its thread is gone, and its thread-locals with it.
                shared.buggify.drop_core_locals(tag, core);
            });
        }
    }

    /// Starts core `core` of the process again after
    /// [`stop_core`](Self::stop_core). It comes back empty: nothing runs on
    /// it until a task spawns work there with [`spawn_on_core`]. The start is
    /// recorded in the trace as [`Event::CoreStart`](crate::Event).
    ///
    /// Does nothing if the process is down or the core is not stopped.
    ///
    /// # Panics
    ///
    /// Panics when called outside the simulation of the process, or if the
    /// process has no core `core`.
    pub fn start_core(self, core: usize) {
        context::with(|shared| {
            let started = {
                let mut cluster = shared.cluster.borrow_mut();
                let state = cluster.process_mut(self);
                check_core(self, state.cores, core);
                state.alive && state.stopped_cores.remove(&core)
            };
            if started {
                shared.record(Event::CoreStart {
                    process: self,
                    core,
                });
            }
        });
    }

    /// Whether core `core` of the process was stopped with
    /// [`stop_core`](Self::stop_core) and has not started since.
    ///
    /// # Panics
    ///
    /// Panics when called outside the simulation of the process, or if the
    /// process has no core `core`.
    #[must_use]
    pub fn is_core_stopped(self, core: usize) -> bool {
        context::with(|shared| {
            let cluster = shared.cluster.borrow();
            let state = cluster.process(self);
            check_core(self, state.cores, core);
            state.stopped_cores.contains(&core)
        })
    }
}

/// Crashes `process`: drops every task it has on every core, and keeps it
/// down until [`restart`]. Does nothing if it is already down.
///
/// The tasks are dropped before any other task runs, including the calling
/// task if it belongs to `process`. Whoever awaits one of them gets
/// [`JoinError::Cancelled`](compio::runtime::JoinError::Cancelled).
pub fn kill(process: Process) {
    let killed = context::with(|shared| {
        let mut cluster = shared.cluster.borrow_mut();
        let state = cluster.process_mut(process);
        if !state.alive {
            return None;
        }
        state.alive = false;
        Some((
            state.runtimes.clone(),
            cluster::tag(process, state.incarnation),
        ))
    });
    if let Some((runtimes, tag)) = killed {
        for runtime in runtimes {
            runtime.cancel_tagged(tag);
        }
        // Its sockets and files close as the OS closes them.
        #[cfg(compio_sim)]
        context::with(|shared| shared.world().with_state(|st| st.close_owned_by(process)));
        // Callbacks still see its process-local state, which dies after them.
        lifecycle::emit_about(LifecycleEvent::ProcessKill(process), Some(tag));
        #[cfg(compio_sim)]
        context::with(|shared| shared.buggify.drop_locals(tag));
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
#[must_use]
pub fn is_alive(process: Process) -> bool {
    context::with(|shared| shared.cluster.borrow().process(process).alive)
}

/// The process the calling task belongs to, or `None` outside any process.
#[must_use]
pub fn current() -> Option<Process> {
    context::with(|_| ());
    cluster::process_of(Runtime::with_current(|rt| rt.current_tag()))
}

/// Boots a new incarnation of a process that is down.
pub(crate) fn boot(process: Process) {
    let (tag, main, runtime, spawned_at) = context::with(|shared| {
        let runtime = runtimes_of(shared, process).swap_remove(0);
        let mut cluster = shared.cluster.borrow_mut();
        let state = cluster.process_mut(process);
        debug_assert!(!state.alive);
        state.incarnation += 1;
        assert!(
            cluster::incarnation_fits(state.incarnation),
            "process restarted too often"
        );
        state.alive = true;
        // A new incarnation boots with every core.
        state.stopped_cores.clear();
        (
            cluster::tag(process, state.incarnation),
            state.main.clone(),
            runtime,
            state.spawned_at,
        )
    });

    context::with(|shared| {
        shared.as_active(Some((process, 0)), || {
            runtime.enter(|| boot_on(shared, &runtime, tag, main, spawned_at))
        })
    });
    lifecycle::emit_about(LifecycleEvent::ProcessBoot(process), Some(tag));
}

fn boot_on(
    shared: &Shared,
    rt: &Runtime,
    tag: TaskTag,
    main: Main,
    spawned_at: Option<&'static Location<'static>>,
) {
    // Nobody awaits `main`: a panic in it reaches the simulation through the
    // runtime's unread-panic handler, in the tick it happens in.
    rt.with_tag(tag, || {
        // Tasks that calling `main` spawns keep their own sites; only its
        // future is named after the call that spawned the process.
        let main = main();
        match spawned_at {
            Some(site) => shared.spawning_at(site, || compio::runtime::spawn(main)),
            None => compio::runtime::spawn(main),
        }
    })
    .detach();
}

/// The handler every runtime of a simulation gets for the panic of a task
/// whose result nobody reads: a detached task, or one whose `JoinHandle` was
/// dropped unread. The panic fails the simulation.
pub(crate) fn unread_panic_handler() -> PanicHandler {
    PanicHandler::new(|_task, payload| {
        // This runs inside a tick or a `JoinHandle`'s drop, where a panic
        // would abort the process: only record the panic, never panic.
        if let Some(shared) = context::current() {
            shared.fail(payload);
        }
    })
}

/// The runtimes of the cores of `process`, built at its first boot.
fn runtimes_of(shared: &Shared, process: Process) -> Vec<Runtime> {
    let cores = {
        let cluster = shared.cluster.borrow();
        let state = cluster.process(process);
        if !state.runtimes.is_empty() {
            return state.runtimes.clone();
        }
        state.cores
    };
    let traced = shared.is_tracing();
    let runtimes: Vec<_> = (0..cores)
        .map(|core| {
            let mut builder = RuntimeBuilder::new();
            // One poll per tick, so that the run loop can interleave cores
            // and processes at every await.
            builder
                .clock(shared.clock.clone())
                .event_interval(1)
                .on_unobserved_panic(unread_panic_handler());
            let runtime = traced.then_some(Some((process, core)));
            if let Some(factory) = shared.scheduling.factory(runtime) {
                builder.scheduler(factory);
            }
            builder
                .build()
                .expect("compio-sim: cannot build the runtime of a process")
        })
        .collect();
    shared
        .cluster
        .borrow_mut()
        .set_runtimes(process, runtimes.clone());
    runtimes
}

/// The first panic of a process, kept for the simulation to resume.
pub(crate) type Panic = Box<dyn Any + Send>;

/// What a process is for, which decides the faults it suffers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Role {
    /// Part of the system under test: fault workloads may kill it.
    #[default]
    Server,
    /// Drives or checks the system, as a [`Sim::client`](crate::Sim::client)
    /// does: fault workloads never kill it, though network faults still
    /// reach its machine.
    Tester,
}

/// The [`Role`] of `process`.
///
/// # Panics
///
/// Panics when called outside the simulation of the process.
#[must_use]
pub fn role(process: Process) -> Role {
    context::with(|shared| shared.cluster.borrow().process(process).role)
}
